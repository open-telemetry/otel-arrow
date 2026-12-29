// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Shared TLS test certificate generation utilities (rcgen-only).

use rcgen::{
    BasicConstraints, CertificateParams, CustomExtension, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose,
};
use std::fs;
use std::path::Path;

/// Re-exported for tests to avoid importing `rcgen` directly.
pub use rcgen::ExtendedKeyUsagePurpose as ExtendedKeyUsage;

/// Certificate and private key pair in PEM format.
pub struct GeneratedCert {
    /// PEM-encoded certificate.
    pub cert_pem: String,
    /// PEM-encoded private key.
    pub key_pem: String,
}

impl GeneratedCert {
    /// Write certificate and private key to `{name}.crt` and `{name}.key`.
    pub fn write_to_dir(&self, dir: &Path, name: &str) {
        fs::write(dir.join(format!("{name}.crt")), &self.cert_pem).expect("Write cert");
        fs::write(dir.join(format!("{name}.key")), &self.key_pem).expect("Write key");
    }
}

/// CA certificate plus signing issuer for leaf issuance.
pub struct GeneratedCa {
    /// PEM-encoded CA certificate.
    pub cert_pem: String,
    issuer: Issuer<'static, KeyPair>,
}

impl GeneratedCa {
    /// Write CA certificate to `{name}.crt`.
    pub fn write_cert_to_dir(&self, dir: &Path, name: &str) {
        fs::write(dir.join(format!("{name}.crt")), &self.cert_pem).expect("Write CA cert");
    }

    /// Issue a non-CA leaf certificate signed by this CA.
    #[must_use]
    pub fn issue_leaf(
        &self,
        cn: &str,
        san: Option<&str>,
        eku: Option<ExtendedKeyUsagePurpose>,
    ) -> GeneratedCert {
        let mut params = match san {
            Some(san_name) => CertificateParams::new(vec![san_name.to_string()]).expect("SAN"),
            None => CertificateParams::new(Vec::new()).expect("empty SAN"),
        };
        params.distinguished_name.push(DnType::CommonName, cn);
        params.is_ca = IsCa::ExplicitNoCa;
        params.use_authority_key_identifier_extension = true;
        params.key_usages.push(KeyUsagePurpose::DigitalSignature);
        if let Some(eku) = eku {
            params.extended_key_usages.push(eku);
        }

        let key_pair = KeyPair::generate().expect("leaf key");
        let cert = params
            .signed_by(&key_pair, &self.issuer)
            .expect("leaf cert");

        GeneratedCert {
            cert_pem: cert.pem(),
            key_pem: key_pair.serialize_pem(),
        }
    }
}

/// Generate a CA certificate that can issue leaf certificates.
#[must_use]
pub fn generate_ca(cn: &str) -> GeneratedCa {
    let mut params = CertificateParams::new(Vec::new()).expect("empty SAN");
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.distinguished_name.push(DnType::CommonName, cn);
    params.key_usages.push(KeyUsagePurpose::DigitalSignature);
    params.key_usages.push(KeyUsagePurpose::KeyCertSign);
    params.key_usages.push(KeyUsagePurpose::CrlSign);

    let key_pair = KeyPair::generate().expect("ca key");
    let cert = params.self_signed(&key_pair).expect("ca cert");
    let issuer = Issuer::new(params, key_pair);

    GeneratedCa {
        cert_pem: cert.pem(),
        issuer,
    }
}

/// Generate a self-signed certificate.
#[must_use]
pub fn generate_self_signed_cert(cn: &str, san: Option<&str>, is_ca: bool) -> GeneratedCert {
    let mut params = match san {
        Some(san_name) => CertificateParams::new(vec![san_name.to_string()]).expect("SAN"),
        None => CertificateParams::new(Vec::new()).expect("empty SAN"),
    };

    params.distinguished_name.push(DnType::CommonName, cn);
    params.is_ca = if is_ca {
        IsCa::Ca(BasicConstraints::Unconstrained)
    } else {
        IsCa::ExplicitNoCa
    };

    let key_pair = KeyPair::generate().expect("self-signed key");
    let cert = params.self_signed(&key_pair).expect("self-signed cert");

    GeneratedCert {
        cert_pem: cert.pem(),
        key_pem: key_pair.serialize_pem(),
    }
}

/// Generate a self-signed certificate with an unknown critical extension.
#[must_use]
pub fn generate_self_signed_cert_with_unknown_critical_extension(cn: &str) -> GeneratedCert {
    let mut params = CertificateParams::new(vec![cn.to_string()]).expect("SAN");
    params.distinguished_name.push(DnType::CommonName, cn);
    params.is_ca = IsCa::ExplicitNoCa;

    let mut extension =
        CustomExtension::from_oid_content(&[1, 3, 6, 1, 4, 1, 55_555, 1], vec![0x05, 0x00]);
    extension.set_criticality(true);
    params.custom_extensions.push(extension);

    let key_pair = KeyPair::generate().expect("self-signed key");
    let cert = params.self_signed(&key_pair).expect("self-signed cert");

    GeneratedCert {
        cert_pem: cert.pem(),
        key_pem: key_pair.serialize_pem(),
    }
}

/// Generate a self-signed legacy X.509 v1 certificate, which has no extensions.
#[must_use]
pub fn generate_self_signed_x509_v1_cert(cn: &str) -> GeneratedCert {
    use base64::prelude::{BASE64_STANDARD, Engine as _};
    use rcgen::{PublicKeyData, SigningKey};

    fn der(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        if content.len() < 0x80 {
            out.push(content.len() as u8);
        } else {
            let length = content.len().to_be_bytes();
            let skip = length.iter().take_while(|byte| **byte == 0).count();
            out.push(0x80 | (length.len() - skip) as u8);
            out.extend_from_slice(&length[skip..]);
        }
        out.extend_from_slice(content);
        out
    }

    // AlgorithmIdentifier for ecdsa-with-SHA256 (1.2.840.10045.4.3.2).
    const ECDSA_SHA256: &[u8] = &[
        0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02,
    ];
    let key_pair = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("v1 key");
    let common_name = [der(0x06, &[0x55, 0x04, 0x03]), der(0x0c, cn.as_bytes())].concat();
    let name = der(0x30, &der(0x31, &der(0x30, &common_name)));
    let validity = der(
        0x30,
        &[der(0x17, b"000101000000Z"), der(0x18, b"99991231235959Z")].concat(),
    );
    // Omitting the [0] version field encodes X.509 v1.
    let tbs = der(
        0x30,
        &[
            der(0x02, &[0x01]),
            ECDSA_SHA256.to_vec(),
            name.clone(),
            validity,
            name,
            key_pair.subject_public_key_info(),
        ]
        .concat(),
    );
    let signature = [&[0x00][..], &key_pair.sign(&tbs).expect("v1 signature")].concat();
    let cert = der(
        0x30,
        &[tbs, ECDSA_SHA256.to_vec(), der(0x03, &signature)].concat(),
    );

    let body = BASE64_STANDARD.encode(cert);
    let mut cert_pem = String::from("-----BEGIN CERTIFICATE-----\n");
    for line in body.as_bytes().chunks(64) {
        cert_pem.push_str(std::str::from_utf8(line).expect("base64 is ASCII"));
        cert_pem.push('\n');
    }
    cert_pem.push_str("-----END CERTIFICATE-----\n");

    GeneratedCert {
        cert_pem,
        key_pem: key_pair.serialize_pem(),
    }
}

/// Generate CA + signed leaf cert and write them to disk.
#[must_use]
pub fn write_ca_and_leaf_to_dir(
    dir: &Path,
    ca_name: &str,
    ca_cn: &str,
    cert_name: &str,
    cert_cn: &str,
    cert_san: Option<&str>,
    cert_eku: Option<ExtendedKeyUsage>,
) -> (GeneratedCa, GeneratedCert) {
    let ca = generate_ca(ca_cn);
    ca.write_cert_to_dir(dir, ca_name);

    let leaf = ca.issue_leaf(cert_cn, cert_san, cert_eku);
    leaf.write_to_dir(dir, cert_name);

    (ca, leaf)
}
