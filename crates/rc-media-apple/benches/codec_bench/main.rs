//! RabbitControl Apple Media (`rc-decode-vt` + `rc-media-apple`) 编解码深度性能基准与瓶颈归因套件。
//!
//! 运行方式（macOS Apple Silicon / Intel 真机）：
//! ```sh
//! cargo bench -p rc-media-apple --bench codec_bench
//! cargo bench -p rc-media-apple --bench codec_bench -- --frames 240 --json /tmp/apple-media-codec-bench.json
//! ```
//!
//! 覆盖三大维度：
//! 1. **真实 VideoToolbox H.264 / HEVC 编码 + `rc_decode_vt::VtDecoder` 全矩阵实测**
//!    （`1920x1080` / `2560x1440` / `3440x1440` / `3840x2160` × H.264 & HEVC，冷启动建会话、P50/P95/P99/Max、极限吞吐 FPS、帧体积与 NAL 计数）；
//! 2. **解码热路径逐段 A/B 归因微基准**（直接复用真实硬编产出帧）：
//!    - Exp 2A：Annex-B → AVCC/HVCC 转换（现网 `split_nals`+2-pass vs 单遍零分配 SWAR vs 直通 AVCC）
//!    - Exp 2B：`CMBlockBuffer` 拷贝开销（`AlwaysCopyDataFlag` vs `kCFAllocatorNull` 零拷贝）
//!    - Exp 2C：`VTDecompressionSessionDecodeFrame` 同步内联（`decodeFlags=0` 实证 + 去邮箱锁）vs 异步流水线（Depth 1 / 2 / 4）
//!    - Exp 2D：`VTDecompressionSessionCreate` 默认 `null` vs 显式硬件 + Metal/IOSurface 属性
//! 3. **`rc-media-apple` `FramePumpRenderer` 与 C ABI 帧取放 FFI 开销对比**
//!    （现网 JSON + `CString` 堆分配 vs 零分配 `#[repr(C)]` 结构体出参）。

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("codec_bench 仅支持在 macOS 上运行 VideoToolbox 硬件编解码基准。");
}

#[cfg(target_os = "macos")]
fn main() {
    if let Err(e) = run() {
        eprintln!("基准运行失败: {e}");
        std::process::exit(1);
    }
}

#[cfg(target_os = "macos")]
mod decode_ab;
#[cfg(target_os = "macos")]
mod micro_benches;
#[cfg(target_os = "macos")]
mod raw_vt;
#[cfg(target_os = "macos")]
mod stream_gen;

#[cfg(target_os = "macos")]
use rc_encode::Codec;
#[cfg(target_os = "macos")]
use std::fs;

#[cfg(target_os = "macos")]
use decode_ab::{bench_cmblockbuffer_copy, bench_decode_ab_experiments};
#[cfg(target_os = "macos")]
use micro_benches::{
    bench_bitstream_conversion, bench_frame_pump_ffi, bench_vt_decoder, MatrixRow,
};
#[cfg(target_os = "macos")]
use raw_vt::{round2, LatencySummary, PixelPool};
#[cfg(target_os = "macos")]
use stream_gen::generate_real_stream;

#[cfg(target_os = "macos")]
struct BenchArgs {
    frames: usize,
    json_out: Option<String>,
}

#[cfg(target_os = "macos")]
fn parse_args() -> BenchArgs {
    let mut frames = 150usize;
    let mut json_out = None;
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--frames" if i + 1 < args.len() => {
                if let Ok(n) = args[i + 1].parse::<usize>() {
                    frames = n.max(20);
                }
                i += 2;
            }
            "--json" if i + 1 < args.len() => {
                json_out = Some(args[i + 1].clone());
                i += 2;
            }
            _ => i += 1,
        }
    }
    BenchArgs { frames, json_out }
}

#[cfg(target_os = "macos")]
fn run() -> Result<(), String> {
    let args = parse_args();
    println!("==========================================================================================");
    println!(
        "RabbitControl Apple Media (`rc-decode-vt` + `rc-media-apple`) 硬件编解码性能与瓶颈基准"
    );
    println!(
        "  每场景帧数: {} 帧（16 块高熵桌面 IOSurface '420v' 动态循环池）",
        args.frames
    );
    println!("==========================================================================================\n");

    let specs: &[(u32, u32, u32, u32)] = &[
        (1920, 1080, 120, 20_000_000),
        (2560, 1440, 120, 35_000_000),
        (3440, 1440, 120, 60_000_000),
        (3840, 2160, 120, 80_000_000),
    ];

    println!(
        "{:<15} {:<5} {:>6} {:>7} {:>6} | {:>13} {:>7} | {:>7} {:>13} {:>7} {:>6}",
        "Resolution",
        "Codec",
        "IDR KB",
        "P avgKB",
        "NAL/f",
        "Enc P50/P95",
        "EncFPS",
        "ColdIDR",
        "Dec P50/P95",
        "DecFPS",
        "IOSurf"
    );
    println!("{}", "-".repeat(108));

    let mut matrix_json = Vec::new();
    let mut ab_json = serde_json::Map::new();
    let mut saved_pool_1080: Option<PixelPool> = None;

    for &(w, h, fps, bps) in specs {
        let pool = PixelPool::new(w, h, 16)?;
        for &codec in &[Codec::H264, Codec::Hevc] {
            let stream = generate_real_stream(codec, w, h, fps, bps, args.frames, &pool)?;
            let (cold_idr_ms, dec_sum, dec_max_fps, has_iosurf, pixfmt) =
                bench_vt_decoder(&stream)?;

            let idr_kb = stream.frames[0].annexb.len() as f64 / 1024.0;
            let p_count = stream.frames.len().saturating_sub(1).max(1);
            let p_avg_kb = stream
                .frames
                .iter()
                .skip(1)
                .map(|f| f.annexb.len() as f64)
                .sum::<f64>()
                / (p_count as f64 * 1024.0);
            let avg_nals = stream
                .frames
                .iter()
                .map(|f| f.nal_count as f64)
                .sum::<f64>()
                / stream.frames.len() as f64;
            let enc_sum = LatencySummary::from_us(stream.enc_latencies_us.clone());
            let enc_max_fps = stream.enc_latencies_us.len() as f64 / stream.enc_wall_s.max(1e-9);

            let row = MatrixRow {
                label: format!("{w}x{h}@{fps}"),
                codec: codec.as_str(),
                width: w,
                height: h,
                fps,
                bitrate_mbps: f64::from(bps) / 1e6,
                idr_kb,
                p_avg_kb,
                avg_nals,
                enc_init_ms: stream.enc_init_us / 1000.0,
                enc_summary: enc_sum,
                enc_max_fps,
                dec_cold_idr_ms: cold_idr_ms,
                dec_summary: dec_sum,
                dec_max_fps,
                dec_out_has_iosurface: has_iosurf,
                dec_out_pixfmt: pixfmt,
            };

            println!(
                "{:<15} {:<5} {:>6.1} {:>7.1} {:>6.1} | {:>5.2}/{:<5.2}ms {:>6.1} | {:>5.2}ms {:>5.2}/{:<5.2}ms {:>6.1} {:>6}",
                row.label,
                row.codec,
                row.idr_kb,
                row.p_avg_kb,
                row.avg_nals,
                row.enc_summary.p50_us / 1000.0,
                row.enc_summary.p95_us / 1000.0,
                row.enc_max_fps,
                row.dec_cold_idr_ms,
                row.dec_summary.p50_us / 1000.0,
                row.dec_summary.p95_us / 1000.0,
                row.dec_max_fps,
                if row.dec_out_has_iosurface { "yes" } else { "NO" },
            );

            matrix_json.push(serde_json::json!({
                "resolution": format!("{}x{}", row.width, row.height),
                "fps": row.fps,
                "codec": row.codec,
                "target_mbps": row.bitrate_mbps,
                "idr_kb": round2(row.idr_kb),
                "p_avg_kb": round2(row.p_avg_kb),
                "avg_nals": round2(row.avg_nals),
                "enc_init_ms": round2(row.enc_init_ms),
                "enc_max_fps": round2(row.enc_max_fps),
                "enc_latency": row.enc_summary.to_json(),
                "dec_cold_idr_ms": round2(row.dec_cold_idr_ms),
                "dec_max_fps": round2(row.dec_max_fps),
                "dec_latency": row.dec_summary.to_json(),
                "dec_out_has_iosurface": row.dec_out_has_iosurface,
                "dec_out_pixfmt_hex": format!("0x{:08x}", row.dec_out_pixfmt),
            }));

            // 对 1080p 与 4K 跑全套解码瓶颈 A/B 归因微基准
            if (w == 1920 && h == 1080) || (w == 3840 && h == 2160) {
                let key = format!("{w}x{h}_{}", codec.as_str());
                let bs = bench_bitstream_conversion(&stream);
                let blk = bench_cmblockbuffer_copy(&stream)?;
                let ab = bench_decode_ab_experiments(&stream)?;
                ab_json.insert(
                    key,
                    serde_json::json!({
                        "bitstream_annexb_to_avcc": bs,
                        "cmblockbuffer_copy": blk,
                        "vt_decode_modes": ab,
                    }),
                );
            }
        }
        if w == 1920 && h == 1080 {
            saved_pool_1080 = Some(pool);
        }
    }

    println!("\n=== Part 2: 解码热路径逐段瓶颈归因（1080p & 4K，真实硬编帧 A/B 对照）===");
    for (k, v) in &ab_json {
        let bs = &v["bitstream_annexb_to_avcc"];
        let blk = &v["cmblockbuffer_copy"];
        let vt = &v["vt_decode_modes"];
        println!(
            "\n[{k}] (P 帧均值 {:.1} KB)",
            bs["avg_frame_kb"].as_f64().unwrap_or(0.0)
        );
        println!(
            "  2A. Annex-B→AVCC/HVCC: 现网标量+Vec分配 = {:>6.2} µs ({:.2} GB/s)  vs  单遍SWAR零分配 = {:>6.2} µs ({:.2} GB/s)  [提速 {:.2}x]",
            bs["current_scalar_us"].as_f64().unwrap_or(0.0),
            bs["current_gb_s"].as_f64().unwrap_or(0.0),
            bs["swar_single_pass_us"].as_f64().unwrap_or(0.0),
            bs["swar_gb_s"].as_f64().unwrap_or(0.0),
            bs["speedup"].as_f64().unwrap_or(0.0),
        );
        println!(
            "  2B. CMBlockBuffer 封装: AlwaysCopyDataFlag = {:>6.2} µs  vs  ZeroCopy(flags=0) = {:>6.2} µs  [省 {:.2} µs, {:.2}x]",
            blk["always_copy_us"].as_f64().unwrap_or(0.0),
            blk["zero_copy_us"].as_f64().unwrap_or(0.0),
            blk["saved_us"].as_f64().unwrap_or(0.0),
            blk["speedup"].as_f64().unwrap_or(0.0),
        );
        println!(
            "  2C. decodeFlags=0 实证: 回调同步内联={}  infoFlags含Async={}",
            vt["sync_flags_0_called_inline"], vt["sync_flags_0_saw_async_info_flag"],
        );
        for (name, field) in [
            (
                "Sync Inline (AlwaysCopy, 无邮箱锁)",
                "sync_inline_always_copy",
            ),
            (
                "Sync Inline (ZeroCopy,   无邮箱锁)",
                "sync_inline_zero_copy",
            ),
            (
                "Sync Inline (ZeroCopy + 显式Metal)",
                "sync_inline_zero_copy_explicit_metal",
            ),
            ("Async Decode (Depth=1)", "async_depth_1"),
            ("Async Decode (Depth=2, 符合铁律1)", "async_depth_2"),
            ("Async Decode (Depth=4, 硬件上限)", "async_depth_4"),
        ] {
            let m = &vt[field];
            let lat = &m["latency"];
            println!(
                "      {:<36}: {:>6.1} fps | P50={:>5.2}ms P95={:>5.2}ms P99={:>5.2}ms",
                name,
                m["fps"].as_f64().unwrap_or(0.0),
                lat["p50_us"].as_f64().unwrap_or(0.0) / 1000.0,
                lat["p95_us"].as_f64().unwrap_or(0.0) / 1000.0,
                lat["p99_us"].as_f64().unwrap_or(0.0) / 1000.0,
            );
        }
    }

    let pump_json = bench_frame_pump_ffi(saved_pool_1080.as_ref().unwrap());
    println!("\n=== Part 3: `rc-media-apple` FramePumpRenderer & C ABI FFI 开销对比 ===");
    println!(
        "  空轮询 take: 现网 JSON+CString = {:>7.1} ns/op  vs  生产 take_raw(原子+C struct) = {:>5.1} ns/op  [提速 {:.1}x]",
        pump_json["empty_poll_current_json_ns"].as_f64().unwrap_or(0.0),
        pump_json["empty_poll_prod_take_raw_ns"].as_f64().unwrap_or(0.0),
        pump_json["empty_poll_speedup"].as_f64().unwrap_or(0.0),
    );
    println!(
        "  有帧命中(对称全链): JSON+CF = {:>7.1} ns/op  vs  C struct+CF = {:>5.1} ns/op  [提速 {:.1}x]",
        pump_json["hit_current_json_roundtrip_ns"].as_f64().unwrap_or(0.0),
        pump_json["hit_c_struct_with_cf_retain_release_ns"].as_f64().unwrap_or(0.0),
        pump_json["hit_speedup"].as_f64().unwrap_or(0.0),
    );

    let full_report = serde_json::json!({
        "frames_per_scenario": args.frames,
        "matrix": matrix_json,
        "decode_ab_attribution": ab_json,
        "frame_pump_ffi": pump_json,
    });

    if let Some(path) = args.json_out {
        let body = serde_json::to_string_pretty(&full_report)
            .map_err(|e| format!("序列化 JSON 失败: {e}"))?;
        fs::write(&path, body).map_err(|e| format!("写入 {path} 失败: {e}"))?;
        println!("\nJSON 报告已保存至: {path}");
    }

    Ok(())
}
