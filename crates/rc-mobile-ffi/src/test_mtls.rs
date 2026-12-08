//! 测试用临时 ECDSA P-256 mTLS 证书束生成器（运行时基于 `ring` 生成，零静态开发私钥）。

use std::sync::OnceLock;

use rc_client_core::relay_transport::SessionMtlsBundle;
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};

const OID_EC_PUBLIC_KEY: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01];
const OID_PRIME256V1: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];
const OID_ECDSA_WITH_SHA256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02];
const OID_COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];
const OID_BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1D, 0x13];

fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 4);
    out.push(tag);
    if body.len() < 128 {
        out.push(body.len() as u8);
    } else if body.len() <= 0xFF {
        out.push(0x81);
        out.push(body.len() as u8);
    } else {
        out.push(0x82);
        out.push((body.len() >> 8) as u8);
        out.push((body.len() & 0xFF) as u8);
    }
    out.extend_from_slice(body);
    out
}

fn der_sequence(body: &[u8]) -> Vec<u8> {
    der_tlv(0x30, body)
}

fn der_oid(oid: &[u8]) -> Vec<u8> {
    der_tlv(0x06, oid)
}

fn der_bit_string(bytes: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(bytes.len() + 1);
    body.push(0x00);
    body.extend_from_slice(bytes);
    der_tlv(0x03, &body)
}

fn b64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn encode_pem(label: &str, der: &[u8]) -> String {
    let b64 = b64_encode(der);
    let mut pem = format!("-----BEGIN {label}-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(chunk).unwrap());
        pem.push('\n');
    }
    pem.push_str(&format!("-----END {label}-----\n"));
    pem
}

fn build_ec_spki_der(uncompressed_pub: &[u8]) -> Vec<u8> {
    let alg_body = [der_oid(OID_EC_PUBLIC_KEY), der_oid(OID_PRIME256V1)].concat();
    let spki = [der_sequence(&alg_body), der_bit_string(uncompressed_pub)].concat();
    der_sequence(&spki)
}

fn build_cn_dn_der(cn: &str) -> Vec<u8> {
    let atv = [der_oid(OID_COMMON_NAME), der_tlv(0x0C, cn.as_bytes())].concat();
    der_sequence(&der_tlv(0x31, &der_sequence(&atv)))
}

fn build_ca_cert_and_leaf_bundle() -> (String, String, String) {
    let rng = SystemRandom::new();
    let ca_pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
    let ca_kp =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, ca_pkcs8.as_ref(), &rng).unwrap();
    let ca_dn = build_cn_dn_der("rc-mobile-ffi-test-ca");
    let ca_spki = build_ec_spki_der(ca_kp.public_key().as_ref());
    let ca_bc_val = der_sequence(&[0x01, 0x01, 0xFF]);
    let ca_ext = der_sequence(
        &[
            der_oid(OID_BASIC_CONSTRAINTS),
            vec![0x01, 0x01, 0xFF],
            der_tlv(0x04, &ca_bc_val),
        ]
        .concat(),
    );
    let ca_exts = der_tlv(0xA3, &der_sequence(&ca_ext));

    let sign_cert = |serial: u8, subject_dn: &[u8], spki: &[u8], exts: &[u8]| -> Vec<u8> {
        let sig_alg = der_sequence(&der_oid(OID_ECDSA_WITH_SHA256));
        let validity = der_sequence(
            &[
                der_tlv(0x17, b"250101000000Z"),
                der_tlv(0x17, b"350101000000Z"),
            ]
            .concat(),
        );
        let mut tbs_body = Vec::new();
        tbs_body.extend_from_slice(&der_tlv(0xA0, &der_tlv(0x02, &[0x02])));
        tbs_body.extend_from_slice(&der_tlv(0x02, &[serial]));
        tbs_body.extend_from_slice(&sig_alg);
        tbs_body.extend_from_slice(&ca_dn);
        tbs_body.extend_from_slice(&validity);
        tbs_body.extend_from_slice(subject_dn);
        tbs_body.extend_from_slice(spki);
        tbs_body.extend_from_slice(exts);
        let tbs = der_sequence(&tbs_body);
        let sig = ca_kp.sign(&rng, &tbs).unwrap();
        der_sequence(&[tbs, sig_alg, der_bit_string(sig.as_ref())].concat())
    };

    let ca_der = sign_cert(1, &ca_dn, &ca_spki, &ca_exts);

    let leaf_pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
    let leaf_kp =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, leaf_pkcs8.as_ref(), &rng)
            .unwrap();
    let leaf_dn = build_cn_dn_der("rc-mobile-ffi-test-client");
    let leaf_spki = build_ec_spki_der(leaf_kp.public_key().as_ref());
    let leaf_bc_val = der_sequence(&[]);
    let leaf_ext = der_sequence(
        &[
            der_oid(OID_BASIC_CONSTRAINTS),
            vec![0x01, 0x01, 0xFF],
            der_tlv(0x04, &leaf_bc_val),
        ]
        .concat(),
    );
    let leaf_exts = der_tlv(0xA3, &der_sequence(&leaf_ext));
    let leaf_der = sign_cert(2, &leaf_dn, &leaf_spki, &leaf_exts);

    (
        encode_pem("CERTIFICATE", &ca_der),
        encode_pem("CERTIFICATE", &leaf_der),
        encode_pem("PRIVATE KEY", leaf_pkcs8.as_ref()),
    )
}

pub(crate) fn ephemeral_mtls_bundle(expected_peer_device_id: &str) -> SessionMtlsBundle {
    static CACHED: OnceLock<(String, String, String)> = OnceLock::new();
    let (ca_cert_pem, cert_pem, key_pem) = CACHED.get_or_init(build_ca_cert_and_leaf_bundle);
    SessionMtlsBundle {
        ca_cert_pem: ca_cert_pem.clone(),
        cert_pem: cert_pem.clone(),
        key_pem: key_pem.clone(),
        local_user_id: "usr-test-ios".to_string(),
        expected_peer_device_id: Some(expected_peer_device_id.to_string()),
        expected_peer_user_id: None,
    }
}
