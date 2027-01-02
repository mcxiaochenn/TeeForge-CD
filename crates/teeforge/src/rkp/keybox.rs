//! 签发证书链校验与 keybox 生成 [Issued chain validation and keybox output]
//!
//! 移植自 Duck-ToolBox 的 `duck-rkp-device::artifacts` 与 `duck-rkp::keybox_xml`（MIT）。
//! Ported from Duck-ToolBox `duck-rkp-device::artifacts` and `duck-rkp::keybox_xml` (MIT).
//!
//! 写入前必须确认：证书链是唯一的 leaf→root 路径，且叶子公钥与本机私钥匹配。
//! Before writing, the chain must be exactly one leaf-to-root path and its leaf
//! must carry the public key of the private key we keep.

use crate::error::{Result, TfError};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use p256::SecretKey;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use x509_cert::Certificate;
use x509_cert::der::asn1::ObjectIdentifier;
use x509_cert::der::{Decode, Encode};

const MAX_CERTIFICATES: usize = 8;
const EC_PUBLIC_KEY_OID: &str = "1.2.840.10045.2.1";
const P256_CURVE_OID: &str = "1.2.840.10045.3.1.7";

#[derive(Clone, Debug)]
struct ParsedCertificate {
    der: Vec<u8>,
    subject_der: Vec<u8>,
    issuer_der: Vec<u8>,
    not_before: u64,
    not_after: u64,
    /// 未压缩 P-256 公钥；非 EC P-256 主体时为 `None`。
    public_key: Option<Vec<u8>>,
}

fn fail(message: impl Into<String>) -> TfError {
    TfError::staged(
        "keybox",
        "chain_invalid",
        format!("RKP 证书链 [RKP certificate chain]: {}", message.into()),
    )
}

/// 完整产物：XML 之外还带上便于排查的 PEM 链、元信息与证书有效期。
/// Everything the caller needs to persist: XML plus a readable chain, metadata, and validity.
pub(crate) struct Built {
    pub(crate) xml: String,
    pub(crate) chain_pem: String,
    pub(crate) device_id: String,
    pub(crate) certificates: usize,
    pub(crate) not_before: u64,
    pub(crate) not_after: u64,
}

/// 同 `build`，但额外返回 PEM 链、device id、证书数量与有效期（叶子生效时间 / 全链最早过期时间）。
pub(crate) fn build_full(secret: &SecretKey, chain_der: &[u8]) -> Result<Built> {
    let chain = parse_chain(chain_der)?;
    ensure_leaf_matches(secret, &chain)?;
    let ordered = leaf_to_root(&chain)?;
    if ordered.len() != chain.len() {
        return Err(fail(
            "存在不在 leaf→root 路径上的证书 [certificate outside the path]",
        ));
    }
    let device_id = device_id(secret);
    let private_key = secret
        .to_sec1_der()
        .map_err(|error| fail(format!("导出私钥失败 [encode private key]: {error}")))?;
    let ordered_certificates = ordered
        .iter()
        .map(|index| &chain[*index])
        .collect::<Vec<_>>();
    let not_before = ordered_certificates
        .first()
        .map_or(0, |cert| cert.not_before);
    let not_after = ordered_certificates
        .iter()
        .map(|cert| cert.not_after)
        .min()
        .unwrap_or(0);
    let mut chain_pem = String::new();
    for certificate in &ordered_certificates {
        chain_pem.push_str(&pem("CERTIFICATE", &certificate.der));
    }
    Ok(Built {
        xml: render_xml(&private_key, &ordered_certificates, &device_id),
        chain_pem,
        device_id,
        certificates: ordered_certificates.len(),
        not_before,
        not_after,
    })
}

fn parse_chain(data: &[u8]) -> Result<Vec<ParsedCertificate>> {
    if data.is_empty() {
        return Err(fail("证书链为空 [empty chain]"));
    }
    if data.len() > crate::rkp::MAX_CHAIN_BYTES {
        return Err(fail("证书链过大 [chain too large]"));
    }
    let mut certificates = Vec::new();
    let mut offset = 0usize;
    while offset < data.len() {
        let slice = &data[offset..];
        let (header, body) = der_len(slice)?;
        let total = header
            .checked_add(body)
            .ok_or_else(|| fail("DER 长度溢出 [length overflow]"))?;
        let end = offset
            .checked_add(total)
            .ok_or_else(|| fail("DER 长度溢出 [length overflow]"))?;
        if end > data.len() {
            return Err(fail("证书截断 [truncated certificate]"));
        }
        let der = &data[offset..end];
        let certificate = Certificate::from_der(der)
            .map_err(|error| fail(format!("解析 X.509 证书失败 [parse certificate]: {error}")))?;
        let tbs = &certificate.tbs_certificate;
        let not_before = tbs.validity.not_before.to_unix_duration().as_secs();
        let not_after = tbs.validity.not_after.to_unix_duration().as_secs();
        certificates.push(ParsedCertificate {
            der: der.to_vec(),
            subject_der: tbs
                .subject
                .to_der()
                .map_err(|error| fail(format!("编码 subject 失败 [encode subject]: {error}")))?,
            issuer_der: tbs
                .issuer
                .to_der()
                .map_err(|error| fail(format!("编码 issuer 失败 [encode issuer]: {error}")))?,
            not_before,
            not_after,
            public_key: p256_spki(tbs),
        });
        if certificates.len() > MAX_CERTIFICATES {
            return Err(fail("证书数量超过 8 [more than 8 certificates]"));
        }
        offset = end;
    }
    Ok(certificates)
}

fn der_len(bytes: &[u8]) -> Result<(usize, usize)> {
    if bytes.len() < 2 {
        return Err(fail("DER 序列截断 [truncated DER]"));
    }
    if bytes[0] != 0x30 {
        return Err(fail(
            "DER 证书必须以 SEQUENCE 开头 [must start with SEQUENCE]",
        ));
    }
    if bytes[1] & 0x80 == 0 {
        return Ok((2, usize::from(bytes[1])));
    }
    if bytes[1] == 0x80 {
        return Err(fail("不支持 DER 不定长 [indefinite length]"));
    }
    let count = usize::from(bytes[1] & 0x7f);
    if count == 0 || count > std::mem::size_of::<usize>() {
        return Err(fail("DER 长度字段无效 [invalid length field]"));
    }
    let length_bytes = bytes
        .get(2..2 + count)
        .ok_or_else(|| fail("DER 长度截断 [truncated length]"))?;
    let mut length = 0usize;
    for byte in length_bytes {
        length = (length << 8) | usize::from(*byte);
    }
    Ok((2 + count, length))
}

/// 叶子证书：链中没有其他证书以其为 issuer。
fn leaf_index(chain: &[ParsedCertificate]) -> Option<usize> {
    chain.iter().position(|candidate| {
        !chain.iter().any(|other| {
            other.subject_der != other.issuer_der && other.issuer_der == candidate.subject_der
        })
    })
}

fn ensure_leaf_matches(secret: &SecretKey, chain: &[ParsedCertificate]) -> Result<()> {
    let leaf = leaf_index(chain)
        .and_then(|index| chain[index].public_key.as_deref())
        .ok_or_else(|| fail("找不到可用的叶子证书 [no usable leaf certificate]"))?;
    if leaf != secret.public_key().to_sec1_bytes().as_ref() {
        return Err(fail(
            "叶子公钥与本机私钥不匹配 [leaf key does not match the private key]",
        ));
    }
    Ok(())
}

fn leaf_to_root(chain: &[ParsedCertificate]) -> Result<Vec<usize>> {
    let start = leaf_index(chain).ok_or_else(|| fail("找不到叶子证书 [no leaf certificate]"))?;
    let mut current = start;
    let mut ordered = vec![start];
    while chain[current].issuer_der != chain[current].subject_der {
        let issuer = chain
            .iter()
            .position(|candidate| candidate.subject_der == chain[current].issuer_der)
            .ok_or_else(|| fail("证书链缺少签发者 [missing issuer]"))?;
        if ordered.contains(&issuer) {
            return Err(fail("证书链存在环 [cycle in chain]"));
        }
        ordered.push(issuer);
        current = issuer;
    }
    Ok(ordered)
}

fn p256_spki(tbs: &x509_cert::TbsCertificate) -> Option<Vec<u8>> {
    let spki = &tbs.subject_public_key_info;
    if spki.algorithm.oid.to_string() != EC_PUBLIC_KEY_OID {
        return None;
    }
    let curve = spki
        .algorithm
        .parameters
        .as_ref()?
        .decode_as::<ObjectIdentifier>()
        .ok()?;
    if curve.to_string() != P256_CURVE_OID {
        return None;
    }
    // 使用 as_bytes() 确保 BIT STRING 的 unused_bits == 0。
    // Use as_bytes() so BIT STRING padding requires unused_bits == 0.
    let point = spki.subject_public_key.as_bytes()?;
    p256::PublicKey::from_sec1_bytes(point)
        .ok()
        .map(|key| key.to_sec1_bytes().to_vec())
}

fn device_id(secret: &SecretKey) -> String {
    let digest = Sha256::digest(secret.public_key().to_sec1_bytes());
    format!("teeforge-{}", crate::hex_encode(&digest[..6]))
}

fn render_xml(private_key_der: &[u8], chain: &[&ParsedCertificate], device_id: &str) -> String {
    let mut xml = String::new();
    writeln!(xml, "<?xml version=\"1.0\"?>").unwrap();
    writeln!(xml, "<AndroidAttestation>").unwrap();
    writeln!(xml, "    <NumberOfKeyboxes>1</NumberOfKeyboxes>").unwrap();
    writeln!(
        xml,
        "    <Keybox DeviceID=\"{}\">",
        escape_attribute(device_id)
    )
    .unwrap();
    writeln!(xml, "        <Key algorithm=\"ecdsa\">").unwrap();
    writeln!(xml, "            <PrivateKey format=\"pem\">").unwrap();
    writeln!(
        xml,
        "{}",
        indent(&pem("EC PRIVATE KEY", private_key_der), "                ")
    )
    .unwrap();
    writeln!(xml, "            </PrivateKey>").unwrap();
    writeln!(xml, "            <CertificateChain>").unwrap();
    writeln!(
        xml,
        "                <NumberOfCertificates>{}</NumberOfCertificates>",
        chain.len()
    )
    .unwrap();
    for certificate in chain {
        let certificate_pem = pem("CERTIFICATE", &certificate.der);
        writeln!(xml, "                <Certificate format=\"pem\">").unwrap();
        writeln!(xml, "{}", indent(&certificate_pem, "                    ")).unwrap();
        writeln!(xml, "                </Certificate>").unwrap();
    }
    writeln!(xml, "            </CertificateChain>").unwrap();
    writeln!(xml, "        </Key>").unwrap();
    writeln!(xml, "    </Keybox>").unwrap();
    writeln!(xml, "</AndroidAttestation>").unwrap();
    xml
}

fn pem(label: &str, der: &[u8]) -> String {
    let encoded = STANDARD.encode(der);
    let mut pem = String::new();
    writeln!(pem, "-----BEGIN {label}-----").unwrap();
    for chunk in encoded.as_bytes().chunks(64) {
        writeln!(pem, "{}", String::from_utf8_lossy(chunk)).unwrap();
    }
    write!(pem, "-----END {label}-----").unwrap();
    pem
}

fn indent(block: &str, prefix: &str) -> String {
    block
        .lines()
        .map(|line| format!("{prefix}{line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn escape_attribute(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(character),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret(seed: u8) -> SecretKey {
        SecretKey::from_slice(&[seed; 32]).expect("valid scalar")
    }

    #[test]
    fn der_length_parser_handles_short_and_long_forms() {
        assert_eq!(der_len(&[0x30, 0x05]).unwrap(), (2, 5));
        assert_eq!(der_len(&[0x30, 0x81, 0x80]).unwrap(), (3, 128));
        assert_eq!(der_len(&[0x30, 0x82, 0x01, 0x00]).unwrap(), (4, 256));
        assert!(der_len(&[0x30, 0x80]).is_err());
        assert!(der_len(&[0x31, 0x00]).is_err());
    }

    #[test]
    fn truncated_chain_is_rejected() {
        assert!(parse_chain(&[0x30, 0x05, 0x01]).is_err());
        assert!(parse_chain(&[]).is_err());
    }

    #[test]
    fn device_id_is_stable_and_escaped() {
        let first = device_id(&secret(1));
        assert_eq!(first, device_id(&secret(1)));
        assert!(first.starts_with("teeforge-"));
        assert_eq!(escape_attribute("a\"<&>'"), "a&quot;&lt;&amp;&gt;&apos;");
    }

    #[test]
    fn pem_wraps_at_64_columns() {
        let block = pem("CERTIFICATE", &[0u8; 96]);
        assert!(block.starts_with("-----BEGIN CERTIFICATE-----\n"));
        assert!(block.ends_with("-----END CERTIFICATE-----"));
        for line in block
            .lines()
            .skip(1)
            .take_while(|line| !line.starts_with("-----"))
        {
            assert!(line.len() <= 64);
        }
    }

    fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        if body.len() < 128 {
            out.push(body.len() as u8);
        } else if body.len() < 256 {
            out.push(0x81);
            out.push(body.len() as u8);
        } else {
            out.push(0x82);
            out.extend_from_slice(&(body.len() as u16).to_be_bytes());
        }
        out.extend_from_slice(body);
        out
    }

    fn der_name(cn: &str) -> Vec<u8> {
        // SEQUENCE { SET { SEQUENCE { OID 2.5.4.3 (CN), UTF8String cn } } }
        let oid = [0x06, 0x03, 0x55, 0x04, 0x03];
        let val = der_tlv(0x0c, cn.as_bytes());
        let mut atv = Vec::new();
        atv.extend_from_slice(&oid);
        atv.extend_from_slice(&val);
        der_tlv(0x30, &der_tlv(0x31, &der_tlv(0x30, &atv)))
    }

    fn synthetic_cert(subject: &str, issuer: &str, public_key: &p256::PublicKey) -> Vec<u8> {
        // AlgorithmIdentifier: ecdsa-with-SHA256 (1.2.840.10045.4.3.2)
        let sig_alg = der_tlv(
            0x30,
            &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02],
        );
        // Validity: UTCTime 260101000000Z .. 360101000000Z
        let mut validity_body = Vec::new();
        validity_body.extend_from_slice(&der_tlv(0x17, b"260101000000Z"));
        validity_body.extend_from_slice(&der_tlv(0x17, b"360101000000Z"));
        let validity = der_tlv(0x30, &validity_body);
        // SubjectPublicKeyInfo: id-ecPublicKey (1.2.840.10045.2.1) + prime256v1 (1.2.840.10045.3.1.7)
        let spki_alg = der_tlv(
            0x30,
            &[
                0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, // id-ecPublicKey
                0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, // prime256v1
            ],
        );
        let mut key_bits = vec![0x00]; // unused_bits = 0
        key_bits.extend_from_slice(public_key.to_sec1_bytes().as_ref());
        let mut spki_body = spki_alg;
        spki_body.extend_from_slice(&der_tlv(0x03, &key_bits));
        let spki = der_tlv(0x30, &spki_body);

        let mut tbs_body = Vec::new();
        tbs_body.extend_from_slice(&der_tlv(0xa0, &[0x02, 0x01, 0x02])); // v3
        tbs_body.extend_from_slice(&[0x02, 0x01, 0x01]); // serial = 1
        tbs_body.extend_from_slice(&sig_alg);
        tbs_body.extend_from_slice(&der_name(issuer));
        tbs_body.extend_from_slice(&validity);
        tbs_body.extend_from_slice(&der_name(subject));
        tbs_body.extend_from_slice(&spki);
        let tbs = der_tlv(0x30, &tbs_body);

        let mut cert_body = tbs;
        cert_body.extend_from_slice(&sig_alg);
        cert_body.extend_from_slice(&der_tlv(0x03, &[0x00, 0x30, 0x00])); // dummy signature BIT STRING
        der_tlv(0x30, &cert_body)
    }

    #[test]
    fn build_full_orders_chain_and_validates_leaf_key() {
        let leaf_key = secret(11);
        let root_key = secret(22);
        let other_key = secret(33);
        let root = synthetic_cert("RootCA", "RootCA", &root_key.public_key());
        let leaf = synthetic_cert("LeafCert", "RootCA", &leaf_key.public_key());

        // 传入 root 在前、leaf 在后的顺序，验证 build_full 重排为 leaf→root 并通过 keybox_format::validate。
        let mut combined = Vec::new();
        combined.extend_from_slice(&root);
        combined.extend_from_slice(&leaf);

        let built = build_full(&leaf_key, &combined).expect("valid 2-cert chain");
        assert_eq!(built.certificates, 2);
        assert!(built.device_id.starts_with("teeforge-"));
        // 2026-01-01T00:00:00Z = 1767225600, 2036-01-01T00:00:00Z = 2082758400
        assert_eq!(built.not_before, 1_767_225_600);
        assert_eq!(built.not_after, 2_082_758_400);
        crate::keybox_format::validate(built.xml.as_bytes()).expect("generated XML must be valid");

        // 私钥与叶子公钥不匹配时必须返回 keybox 阶段错误。
        let Err(err) = build_full(&other_key, &combined) else {
            panic!("key mismatch must fail");
        };
        assert_eq!(err.stage(), Some("keybox"));
    }
}
