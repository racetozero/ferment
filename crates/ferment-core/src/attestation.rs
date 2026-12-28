//! Build provenance of homebrew/core bottles, checked before a bottle is
//! poured.
//!
//! Homebrew's CI signs every bottle with Sigstore and publishes the signature
//! bundle in the bottle's own OCI manifest, which ferment downloads anyway, so
//! the check needs no request and no token. A bundle proves that one of
//! homebrew/core's publishing workflows signed the bottle's SHA-256:
//!
//! 1. The Rekor transparency log signed its entry (the inclusion promise, the
//!    Merkle proof and the checkpoint), which fixes the signing time.
//! 2. A Fulcio CA issued the signing certificate, valid at that time, and a
//!    certificate transparency log recorded it.
//! 3. The certificate names the repository, workflow, branch and hosted runner.
//! 4. The certificate's key signed the statement, and the log entry is for
//!    that statement and certificate.
//! 5. The statement lists the bottle's SHA-256 and file name.
//!
//! The rules, the trust policies and `trusted_root.json` are those of brew's
//! `Homebrew::Attestation::Verifier`. The keys are pinned, so a bottle signed
//! after Sigstore changes them needs a newer ferment.

use crate::config::{Arch, Config};
use crate::download::{BottleJob, DEFAULT_BOTTLE_DOMAIN, image_name};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1, ECDSA_P384_SHA384_ASN1, UnparsedPublicKey};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use jiff::Timestamp;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;

/// The oldest macOS Homebrew builds bottles for
/// (`HOMEBREW_MACOS_OLDEST_SUPPORTED`).
const OLDEST_SUPPORTED_MACOS: u32 = 15;

/// Whose signatures count. The numeric IDs survive a rename, so another
/// repository cannot take over a trusted name.
struct Policy {
    repository: &'static str,
    repository_id: &'static str,
    owner_id: &'static str,
    workflows: &'static [&'static str],
    /// Each trusted branch and, when nothing signs from it any more, the last
    /// time a signature from it is valid.
    refs: &'static [(&'static str, Option<&'static str>)],
}

const CORE: Policy = Policy {
    repository: "Homebrew/homebrew-core",
    repository_id: "52855516",
    owner_id: "1503512",
    workflows: &[
        "publish-commit-bottles.yml",
        "dispatch-build-bottle.yml",
        "dispatch-rebottle.yml",
        "create-replacement-pr.yml",
    ],
    refs: &[
        ("refs/heads/main", None),
        ("refs/heads/master", Some("2026-11-10T00:00:00Z")),
    ],
};

/// The bottles published before homebrew/core signed its own.
const BACKFILL: Policy = Policy {
    repository: "trailofbits/homebrew-brew-verify",
    repository_id: "754716714",
    owner_id: "2314423",
    workflows: &["backfill_signatures.yml"],
    refs: &[
        ("refs/heads/main", Some("2024-03-14T00:00:00Z")),
        ("refs/heads/backfill", Some("2024-03-14T00:00:00Z")),
    ],
};

/// Whether bottles are checked: always, unless the user opted out.
pub fn enabled() -> bool {
    std::env::var_os("HOMEBREW_NO_VERIFY_ATTESTATIONS").is_none_or(|value| value.is_empty())
}

/// Check the bundle in a homebrew/core bottle's manifest. A bottle without a
/// bundle passes only where Homebrew no longer builds bottles (Intel and old
/// macOS), because a new one with a bundle will never be published there.
pub fn check(config: &Config, job: &BottleJob, manifest: Option<&serde_json::Value>) -> Result<()> {
    let bundle = manifest
        .and_then(|manifest| manifest.pointer("/annotations/sh.brew.attestation"))
        .and_then(serde_json::Value::as_str);
    let (problem, error) = match bundle {
        Some(bundle) => match verify_bottle(bundle, job) {
            Ok(()) => return Ok(()),
            Err(error) => ("an invalid", error),
        },
        None if required(config) => ("no", anyhow!("none was published with {}", job.file_name)),
        None => return Ok(()),
    };
    bail!(
        "The bottle for {} has {problem} build provenance attestation, so it may not come from Homebrew's build system.\n{error:#}\n\nAn old ferment cannot check every new bottle: run `fm upgrade` to update ferment, then try again. If the bottle is still refused, report it at https://github.com/Homebrew/homebrew-core/issues.\nTo install it without this check, set HOMEBREW_NO_VERIFY_ATTESTATIONS=1",
        job.name
    );
}

fn required(config: &Config) -> bool {
    !config.platform.is_macos()
        || (config.platform.arch == Arch::Arm64
            && config
                .platform
                .macos_version
                .is_none_or(|(major, _)| major >= OLDEST_SUPPORTED_MACOS))
}

fn verify_bottle(bundle: &str, job: &BottleJob) -> Result<()> {
    let core = verify(bundle, &CORE).and_then(|statement| {
        statement.attests(&job.sha256, |name| {
            name == job.file_name || is_tag_of_all_bottle(name, job)
        })
    });
    let Err(core) = core else { return Ok(()) };
    // A backfilled subject is the file name after the hash of the bottle's URL.
    let url = format!(
        "{DEFAULT_BOTTLE_DOMAIN}/{}/blobs/sha256:{}",
        image_name(&job.name),
        job.sha256
    );
    let subject = format!("{}--{}", crate::sha256_hex(url.as_bytes()), job.file_name);
    verify(bundle, &BACKFILL)
        .and_then(|statement| statement.attests(&job.sha256, |name| name == subject))
        .map_err(|backfill| anyhow!("{core:#}\n{backfill:#}"))
}

/// An `all` bottle is one that was the same for every system, so its
/// signature names the bottles of those systems: same name and version, any
/// tag and rebuild.
fn is_tag_of_all_bottle(name: &str, job: &BottleJob) -> bool {
    let stem = format!("{}--{}.", job.name, job.pkg_version);
    let is_all = job
        .file_name
        .strip_prefix(&stem)
        .is_some_and(|rest| rest.starts_with("all.bottle."));
    is_all
        && name
            .strip_prefix(&stem)
            .and_then(|rest| rest.strip_suffix(".tar.gz"))
            .and_then(|rest| rest.split_once('.'))
            .is_some_and(|(tag, rest)| {
                !tag.is_empty()
                    && (rest == "bottle"
                        || rest.strip_prefix("bottle.").is_some_and(|rebuild| {
                            !rebuild.is_empty() && rebuild.bytes().all(|b| b.is_ascii_digit())
                        }))
            })
}

// The bundle is parsed as exactly the form Homebrew publishes: a field that
// is missing, repeated or unknown is an error.

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Bundle {
    media_type: String,
    verification_material: Material,
    dsse_envelope: Envelope,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Material {
    tlog_entries: [LogEntry; 1],
    #[serde(rename = "timestampVerificationData")]
    _timestamps: Empty,
    certificate: Option<RawBytes>,
    x509_certificate_chain: Option<RawChain>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawBytes {
    raw_bytes: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawChain {
    certificates: [RawBytes; 1],
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LogEntry {
    log_index: String,
    log_id: LogId,
    kind_version: KindVersion,
    integrated_time: String,
    inclusion_promise: Promise,
    inclusion_proof: Proof,
    canonicalized_body: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LogId {
    key_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KindVersion {
    kind: String,
    version: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Promise {
    signed_entry_timestamp: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Proof {
    log_index: String,
    root_hash: String,
    tree_size: String,
    hashes: Vec<String>,
    checkpoint: Checkpoint,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    envelope: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Envelope {
    payload: String,
    payload_type: String,
    signatures: [Signature; 1],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Signature {
    sig: String,
}

/// The entry Rekor logged for the envelope.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LoggedEntry {
    api_version: String,
    kind: String,
    spec: LoggedSpec,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LoggedSpec {
    /// The hash of the bytes as uploaded, which the bundle does not keep.
    #[serde(rename = "envelopeHash")]
    _envelope_hash: serde::de::IgnoredAny,
    payload_hash: LoggedHash,
    signatures: [LoggedSignature; 1],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoggedHash {
    algorithm: String,
    value: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoggedSignature {
    signature: String,
    verifier: String,
}

/// The signed in-toto statement.
#[derive(Deserialize)]
struct Statement {
    #[serde(rename = "_type")]
    kind: String,
    #[serde(rename = "predicateType")]
    predicate: String,
    subject: Vec<Subject>,
}

#[derive(Deserialize)]
struct Subject {
    name: String,
    digest: HashMap<String, String>,
}

impl Statement {
    fn attests(&self, sha256: &str, named: impl Fn(&str) -> bool) -> Result<()> {
        let mut same_digest = self
            .subject
            .iter()
            .filter(|subject| {
                subject
                    .digest
                    .get("sha256")
                    .is_some_and(|digest| digest.eq_ignore_ascii_case(sha256))
            })
            .peekable();
        ensure!(
            same_digest.peek().is_some(),
            "the attestation is not for a file with SHA-256 {sha256}"
        );
        ensure!(
            same_digest.any(|subject| named(&subject.name)),
            "the attestation is for another bottle with this SHA-256"
        );
        Ok(())
    }
}

/// Sigstore's public keys and CAs.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrustedRoot {
    tlogs: Vec<TrustedLog>,
    ctlogs: Vec<TrustedLog>,
    certificate_authorities: Vec<Authority>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrustedLog {
    hash_algorithm: String,
    public_key: LogKey,
    log_id: LogId,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LogKey {
    raw_bytes: String,
    key_details: String,
    valid_for: Validity,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Authority {
    cert_chain: AuthorityChain,
    valid_for: Validity,
}

/// The issuing certificate first, the root last.
#[derive(Deserialize)]
struct AuthorityChain {
    certificates: Vec<RawBytes>,
}

#[derive(Deserialize)]
struct Validity {
    start: Timestamp,
    end: Option<Timestamp>,
}

impl Validity {
    fn covers(&self, time: Timestamp) -> bool {
        self.start <= time && self.end.is_none_or(|end| time <= end)
    }
}

/// Verify the bundle's signatures under `policy` and return what it states.
fn verify(bundle: &str, policy: &Policy) -> Result<Statement> {
    let bundle: Bundle =
        serde_json::from_str(bundle).context("the attestation has an unsupported form")?;
    ensure!(
        matches!(
            bundle.media_type.as_str(),
            "application/vnd.dev.sigstore.bundle.v0.3+json"
                | "application/vnd.dev.sigstore.bundle+json;version=0.2"
        ),
        "the attestation has the unsupported type {}",
        bundle.media_type
    );
    let root: TrustedRoot = serde_json::from_str(include_str!("attestation/trusted_root.json"))
        .context("read the built-in Sigstore keys")?;
    let Material {
        tlog_entries: [entry],
        certificate,
        x509_certificate_chain: chain,
        ..
    } = bundle.verification_material;
    let raw = match (certificate, chain) {
        (Some(raw), None) => raw,
        (
            None,
            Some(RawChain {
                certificates: [raw],
            }),
        ) => raw,
        _ => bail!("the attestation needs exactly one certificate"),
    };

    let time = Timestamp::from_second(log_integer(&entry.integrated_time)?.try_into()?)?;
    let body = verify_log_entry(&entry, &root, time)?;
    let der = BASE64.decode(&raw.raw_bytes)?;
    let leaf = Certificate::parse(&der)?;
    let issuer_key = verify_certificate(&leaf, &root, time)?;
    verify_certificate_timestamps(&leaf, &issuer_key, &root, time)?;
    verify_identity(&leaf, policy, time)?;

    let Envelope {
        payload,
        payload_type,
        signatures: [signature],
    } = bundle.dsse_envelope;
    ensure!(
        payload_type == "application/vnd.in-toto+json",
        "the attestation signs the unsupported type {payload_type}"
    );
    let payload = BASE64.decode(&payload)?;
    let mut signed = format!(
        "DSSEv1 {} {payload_type} {} ",
        payload_type.len(),
        payload.len()
    )
    .into_bytes();
    signed.extend_from_slice(&payload);
    verify_p256(leaf.point, &signed, &BASE64.decode(&signature.sig)?)
        .context("the attestation's signature is invalid")?;
    verify_logged(&body, &payload, &signature.sig, &der)?;

    let statement: Statement =
        serde_json::from_slice(&payload).context("read the signed statement")?;
    ensure!(
        statement.kind == "https://in-toto.io/Statement/v1"
            && statement.predicate == "https://slsa.dev/provenance/v1",
        "the attestation is not build provenance"
    );
    Ok(statement)
}

fn verify_p256(point: &[u8], message: &[u8], signature: &[u8]) -> Result<()> {
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, point)
        .verify(message, signature)
        .map_err(|_| anyhow!("the signature does not match"))
}

/// A count in the log. JSON numbers are exact up to 2^53 - 1.
fn log_integer(text: &str) -> Result<u64> {
    ensure!(
        !text.is_empty()
            && text.bytes().all(|byte| byte.is_ascii_digit())
            && (text == "0" || !text.starts_with('0')),
        "{text:?} is not a log number"
    );
    text.parse()
        .ok()
        .filter(|number| *number < 1 << 53)
        .with_context(|| format!("the log number {text} is too large"))
}

/// The P-256 key of the log `id`, if it was in use at `time`.
fn log_key(logs: &[TrustedLog], id: &[u8], time: Timestamp) -> Result<Vec<u8>> {
    for log in logs {
        if log.hash_algorithm == "SHA2_256"
            && log.public_key.key_details == "PKIX_ECDSA_P256_SHA_256"
            && log.public_key.valid_for.covers(time)
            && BASE64.decode(&log.log_id.key_id)? == id
        {
            let der = BASE64.decode(&log.public_key.raw_bytes)?;
            let [spki] = elements(&der)?[..] else {
                bail!("a built-in log key is not one key");
            };
            let (curve, point) = ec_key(spki.content)?;
            ensure!(curve == oid::P256, "a built-in log key is not a P-256 key");
            return Ok(point.to_vec());
        }
    }
    bail!("no trusted log signed the attestation at that time")
}

/// Check the transparency log's promise, proof and checkpoint for the entry,
/// and return the logged body.
fn verify_log_entry(entry: &LogEntry, root: &TrustedRoot, time: Timestamp) -> Result<Vec<u8>> {
    ensure!(
        entry.kind_version.kind == "dsse" && entry.kind_version.version == "0.0.1",
        "the attestation has an unsupported log entry"
    );
    let id = BASE64.decode(&entry.log_id.key_id)?;
    let key = log_key(&root.tlogs, &id, time)?;
    let promise = format!(
        r#"{{"body":"{}","integratedTime":{},"logID":"{}","logIndex":{}}}"#,
        entry.canonicalized_body,
        log_integer(&entry.integrated_time)?,
        crate::hex(&id),
        log_integer(&entry.log_index)?
    );
    let body = BASE64.decode(&entry.canonicalized_body)?;
    verify_p256(
        &key,
        promise.as_bytes(),
        &BASE64.decode(&entry.inclusion_promise.signed_entry_timestamp)?,
    )
    .context("the log's inclusion promise is invalid")?;

    let proof = &entry.inclusion_proof;
    let tree_size = log_integer(&proof.tree_size)?;
    let hashes = proof
        .hashes
        .iter()
        .map(|hash| {
            <[u8; 32]>::try_from(BASE64.decode(hash)?)
                .map_err(|_| anyhow!("the log's inclusion proof is invalid"))
        })
        .collect::<Result<Vec<_>>>()?;
    let computed = merkle_root(&body, log_integer(&proof.log_index)?, tree_size, &hashes)
        .context("the log's inclusion proof is invalid")?;
    ensure!(
        BASE64.decode(&proof.root_hash)? == computed,
        "the log's inclusion proof is invalid"
    );

    // The checkpoint signs the tree size and root of the proof.
    let (note, signatures) = proof
        .checkpoint
        .envelope
        .split_once("\n\n")
        .context("the log's checkpoint is invalid")?;
    let lines: Vec<&str> = note.split('\n').collect();
    let matches_proof = match lines[..] {
        [origin, size, hash, ref extra @ ..] => {
            // Rekor signed a `Timestamp:` line too until early 2024.
            let extra_is_time = match extra {
                [] => true,
                [line] => line.strip_prefix("Timestamp: ").is_some_and(|digits| {
                    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
                }),
                _ => false,
            };
            !origin.is_empty()
                && size == proof.tree_size
                && hash == proof.root_hash
                && extra_is_time
        }
        _ => false,
    };
    ensure!(matches_proof, "the log's checkpoint is not for its proof");
    let signed = format!("{note}\n");
    let verified = signatures.lines().any(|line| {
        line.strip_prefix("\u{2014} ")
            .and_then(|rest| rest.split_once(' '))
            .and_then(|(_, signature)| BASE64.decode(signature).ok())
            .is_some_and(|signature| {
                // A signature starts with the first 4 bytes of the log's id.
                id.get(..4).is_some_and(|hint| signature.starts_with(hint))
                    && verify_p256(&key, signed.as_bytes(), &signature[4..]).is_ok()
            })
    });
    ensure!(verified, "the log's checkpoint has no valid signature");
    Ok(body)
}

/// The root of a log tree from a leaf and its RFC 6962 inclusion proof.
/// `None` when the proof does not fit the tree.
fn merkle_root(leaf: &[u8], index: u64, size: u64, proof: &[[u8; 32]]) -> Option<[u8; 32]> {
    let node = |left: &[u8], right: &[u8]| -> [u8; 32] {
        Sha256::new()
            .chain_update([1])
            .chain_update(left)
            .chain_update(right)
            .finalize()
            .into()
    };
    let mut index = index;
    let mut last = size.checked_sub(1).filter(|last| index <= *last)?;
    let mut root: [u8; 32] = Sha256::new()
        .chain_update([0])
        .chain_update(leaf)
        .finalize()
        .into();
    for sibling in proof {
        if last == 0 {
            return None;
        }
        if index % 2 == 1 || index == last {
            root = node(sibling, &root);
            while index > 0 && index.is_multiple_of(2) {
                index >>= 1;
                last >>= 1;
            }
        } else {
            root = node(&root, sibling);
        }
        index >>= 1;
        last >>= 1;
    }
    (last == 0).then_some(root)
}

/// Check that the log entry is for this statement, signature and certificate.
fn verify_logged(body: &[u8], payload: &[u8], signature: &str, certificate: &[u8]) -> Result<()> {
    let logged: LoggedEntry = serde_json::from_slice(body).context("read the log entry")?;
    let [entry] = &logged.spec.signatures;
    let encoded = BASE64.encode(certificate);
    let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
    for line in encoded.as_bytes().chunks(64) {
        pem.push_str(&String::from_utf8_lossy(line));
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    ensure!(
        logged.kind == "dsse"
            && logged.api_version == "0.0.1"
            && logged.spec.payload_hash.algorithm == "sha256"
            && logged.spec.payload_hash.value == crate::sha256_hex(payload)
            && entry.signature == signature
            && entry.verifier == BASE64.encode(pem),
        "the log entry is not for this attestation"
    );
    Ok(())
}

/// Object identifiers, as DER content.
mod oid {
    pub const EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
    pub const P256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
    pub const P384: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x22];
    pub const ECDSA_SHA384: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03];
    pub const KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x0f];
    pub const SUBJECT_ALT_NAME: &[u8] = &[0x55, 0x1d, 0x11];
    pub const BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x13];
    pub const EXTENDED_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x25];
    pub const CODE_SIGNING: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x03];
    /// 1.3.6.1.4.1.11129.2.4.2
    pub const CERTIFICATE_TIMESTAMPS: &[u8] =
        &[0x2b, 0x06, 0x01, 0x04, 0x01, 0xd6, 0x79, 0x02, 0x04, 0x02];

    /// Fulcio's 1.3.6.1.4.1.57264.1.`claim`.
    pub fn fulcio(claim: u8) -> [u8; 10] {
        [0x2b, 0x06, 0x01, 0x04, 0x01, 0x83, 0xbf, 0x30, 0x01, claim]
    }
}

const SEQUENCE: u8 = 0x30;
const OID: u8 = 0x06;
const BIT_STRING: u8 = 0x03;
const OCTET_STRING: u8 = 0x04;
const UTF8_STRING: u8 = 0x0c;

/// One DER element: its tag, its content, and all of its bytes.
#[derive(Clone, Copy)]
struct Element<'a> {
    tag: u8,
    content: &'a [u8],
    all: &'a [u8],
}

/// Split DER bytes into the elements they hold.
fn elements(mut bytes: &[u8]) -> Result<Vec<Element<'_>>> {
    let mut out = Vec::new();
    while let [tag, first, rest @ ..] = bytes {
        ensure!(tag & 0x1f != 0x1f, "unsupported DER tag");
        let (header, length) = if first & 0x80 == 0 {
            (2, usize::from(*first))
        } else {
            let size = usize::from(first & 0x7f);
            ensure!((1..=3).contains(&size), "unsupported DER length");
            let digits = rest.get(..size).context("truncated DER")?;
            let length = digits
                .iter()
                .fold(0, |sum, byte| sum << 8 | usize::from(*byte));
            // DER has one form for each length.
            ensure!(
                length >= 0x80 && digits.first() != Some(&0),
                "invalid DER length"
            );
            (2 + size, length)
        };
        let all = bytes.get(..header + length).context("truncated DER")?;
        out.push(Element {
            tag: *tag,
            content: &all[header..],
            all,
        });
        bytes = &bytes[all.len()..];
    }
    ensure!(bytes.is_empty(), "truncated DER");
    Ok(out)
}

/// A DER element with this tag and content.
fn der(tag: u8, content: &[u8]) -> Vec<u8> {
    let length = content.len();
    let mut out = vec![tag];
    if length < 0x80 {
        out.push(length as u8);
    } else {
        let bytes = length.to_be_bytes();
        let digits = &bytes[bytes.iter().position(|byte| *byte != 0).unwrap_or(0)..];
        out.push(0x80 | digits.len() as u8);
        out.extend_from_slice(digits);
    }
    out.extend_from_slice(content);
    out
}

/// The curve and point of an elliptic curve key (`SubjectPublicKeyInfo`).
fn ec_key(spki: &[u8]) -> Result<(&[u8], &[u8])> {
    if let [algorithm, key] = elements(spki)?[..]
        && algorithm.tag == SEQUENCE
        && key.tag == BIT_STRING
        && let [kind, curve] = elements(algorithm.content)?[..]
        && kind.tag == OID
        && kind.content == oid::EC_PUBLIC_KEY
        && curve.tag == OID
        && let [0, point @ ..] = key.content
    {
        return Ok((curve.content, point));
    }
    bail!("unsupported public key")
}

#[derive(Clone, Copy)]
struct Extension<'a> {
    id: &'a [u8],
    critical: bool,
    value: &'a [u8],
    all: &'a [u8],
}

/// The parts of an X.509 v3 certificate that the check needs.
struct Certificate<'a> {
    /// What the issuer signed, whole and as its fields.
    signed: &'a [u8],
    fields: Vec<Element<'a>>,
    signature_algorithm: &'a [u8],
    signature: &'a [u8],
    issuer: &'a [u8],
    subject: &'a [u8],
    not_before: String,
    not_after: String,
    /// The whole `SubjectPublicKeyInfo`.
    key: &'a [u8],
    curve: &'a [u8],
    point: &'a [u8],
    extensions: Vec<Extension<'a>>,
}

impl<'a> Certificate<'a> {
    fn parse(der: &'a [u8]) -> Result<Certificate<'a>> {
        Certificate::fields(der)?.context("unsupported certificate")
    }

    fn fields(der: &'a [u8]) -> Result<Option<Certificate<'a>>> {
        let [certificate] = elements(der)?[..] else {
            return Ok(None);
        };
        let [signed, algorithm, signature] = elements(certificate.content)?[..] else {
            return Ok(None);
        };
        let fields = elements(signed.content)?;
        let [
            version,
            _serial,
            inner_algorithm,
            issuer,
            validity,
            subject,
            key,
            ref rest @ ..,
        ] = fields[..]
        else {
            return Ok(None);
        };
        let [0, signature @ ..] = signature.content else {
            return Ok(None);
        };
        // `[0] { INTEGER 2 }` is version 3, the one with extensions.
        if version.all != [0xa0, 3, 2, 1, 2] || inner_algorithm.all != algorithm.all {
            return Ok(None);
        }
        let [algorithm] = elements(algorithm.content)?[..] else {
            return Ok(None);
        };
        let [not_before, not_after] = elements(validity.content)?[..] else {
            return Ok(None);
        };
        let mut extensions = Vec::new();
        if let Some(list) = rest.iter().find(|field| field.tag == 0xa3) {
            let [list] = elements(list.content)?[..] else {
                return Ok(None);
            };
            for extension in elements(list.content)? {
                let parts = elements(extension.content)?;
                let (id, critical, value) = match parts[..] {
                    [id, value] => (id, false, value),
                    [id, critical, value] => (id, critical.all == [1, 1, 0xff], value),
                    _ => return Ok(None),
                };
                if id.tag != OID || value.tag != OCTET_STRING {
                    return Ok(None);
                }
                extensions.push(Extension {
                    id: id.content,
                    critical,
                    value: value.content,
                    all: extension.all,
                });
            }
        }
        let (curve, point) = ec_key(key.content)?;
        Ok(Some(Certificate {
            signed: signed.all,
            signature_algorithm: algorithm.content,
            signature,
            issuer: issuer.all,
            subject: subject.all,
            not_before: certificate_time(not_before)?,
            not_after: certificate_time(not_after)?,
            key: key.all,
            curve,
            point,
            extensions,
            fields,
        }))
    }

    fn valid_at(&self, time: Timestamp) -> bool {
        let time = time.strftime("%Y%m%d%H%M%SZ").to_string();
        self.not_before <= time && time <= self.not_after
    }

    /// Whether `issuer`, a Fulcio CA with a P-384 key, signed this one.
    fn issued_by(&self, issuer: &Certificate<'_>) -> bool {
        self.issuer == issuer.subject
            && self.signature_algorithm == oid::ECDSA_SHA384
            && issuer.curve == oid::P384
            && UnparsedPublicKey::new(&ECDSA_P384_SHA384_ASN1, issuer.point)
                .verify(self.signed, self.signature)
                .is_ok()
    }

    /// The one extension with this id.
    fn extension(&self, id: &[u8]) -> Result<Option<Extension<'a>>> {
        let mut found = self.extensions.iter().filter(|ext| ext.id == id);
        let first = found.next().copied();
        ensure!(
            found.next().is_none(),
            "the certificate repeats an extension"
        );
        Ok(first)
    }
}

/// A certificate's `UTCTime` or `GeneralizedTime` as `YYYYMMDDHHMMSSZ`, which
/// sorts by time.
fn certificate_time(time: Element<'_>) -> Result<String> {
    let text = std::str::from_utf8(time.content).context("invalid certificate time")?;
    let full = match time.tag {
        0x17 if text < "50" => format!("20{text}"),
        0x17 => format!("19{text}"),
        _ => text.to_owned(),
    };
    ensure!(
        full.len() == 15
            && full.ends_with('Z')
            && full[..14].bytes().all(|byte| byte.is_ascii_digit()),
        "invalid certificate time"
    );
    Ok(full)
}

/// Check that a trusted Fulcio CA issued the certificate for code signing and
/// that it was valid at `time`. Returns the issuer's `SubjectPublicKeyInfo`.
fn verify_certificate(
    leaf: &Certificate<'_>,
    root: &TrustedRoot,
    time: Timestamp,
) -> Result<Vec<u8>> {
    let known = [
        oid::KEY_USAGE,
        oid::EXTENDED_KEY_USAGE,
        oid::SUBJECT_ALT_NAME,
        oid::BASIC_CONSTRAINTS,
    ];
    ensure!(
        leaf.extensions
            .iter()
            .all(|extension| !extension.critical || known.contains(&extension.id)),
        "the certificate has an unknown critical extension"
    );
    // Not a CA: no constraints, or an empty (`CA:FALSE`) critical one.
    let is_leaf = leaf
        .extension(oid::BASIC_CONSTRAINTS)?
        .is_none_or(|constraints| constraints.critical && constraints.value == [SEQUENCE, 0]);
    // Bit 0 is digitalSignature, bit 5 keyCertSign.
    let usage = leaf
        .extension(oid::KEY_USAGE)?
        .and_then(|usage| match usage.value {
            [BIT_STRING, _, _, bits, ..] => Some(*bits),
            _ => None,
        })
        .unwrap_or(0);
    ensure!(
        is_leaf && usage & 0x80 != 0 && usage & 0x04 == 0,
        "the certificate is not for signing"
    );
    let purposes = match leaf.extension(oid::EXTENDED_KEY_USAGE)? {
        Some(extension) => match elements(extension.value)?[..] {
            [list] => elements(list.content)?,
            _ => Vec::new(),
        },
        None => Vec::new(),
    };
    ensure!(
        purposes
            .iter()
            .any(|purpose| purpose.tag == OID && purpose.content == oid::CODE_SIGNING),
        "the certificate is not for code signing"
    );
    ensure!(
        leaf.curve == oid::P256,
        "the certificate has an unsupported key"
    );
    for authority in &root.certificate_authorities {
        if !authority.valid_for.covers(time) {
            continue;
        }
        let ders = authority
            .cert_chain
            .certificates
            .iter()
            .map(|raw| Ok(BASE64.decode(&raw.raw_bytes)?))
            .collect::<Result<Vec<Vec<u8>>>>()?;
        let chain = ders
            .iter()
            .map(|der| Certificate::parse(der))
            .collect::<Result<Vec<_>>>()?;
        // Each certificate is issued by the next one, and the root by itself.
        let mut issuers = chain.iter().chain(chain.last());
        let mut child = leaf;
        let trusted = leaf.valid_at(time)
            && !chain.is_empty()
            && issuers.all(|issuer| {
                let ok = issuer.valid_at(time) && child.issued_by(issuer);
                child = issuer;
                ok
            });
        if trusted {
            return Ok(chain[0].key.to_vec());
        }
    }
    bail!("no trusted Sigstore CA issued the certificate, or it was not valid when it signed")
}

/// Check the signed certificate timestamps (RFC 6962): a certificate
/// transparency log recorded the certificate. The log signs the certificate
/// without the extension that holds these timestamps.
fn verify_certificate_timestamps(
    leaf: &Certificate<'_>,
    issuer_key: &[u8],
    root: &TrustedRoot,
    time: Timestamp,
) -> Result<()> {
    fn take<'a>(bytes: &mut &'a [u8], count: usize) -> Result<&'a [u8]> {
        let (taken, rest) = bytes
            .split_at_checked(count)
            .context("truncated certificate timestamp")?;
        *bytes = rest;
        Ok(taken)
    }
    /// Bytes after their 2-byte length.
    fn take_prefixed<'a>(bytes: &mut &'a [u8]) -> Result<&'a [u8]> {
        let length = take(bytes, 2)?;
        take(bytes, usize::from(length[0]) << 8 | usize::from(length[1]))
    }
    let extension = leaf
        .extension(oid::CERTIFICATE_TIMESTAMPS)?
        .context("the certificate has no transparency log timestamp")?;
    let [octets] = elements(extension.value)?[..] else {
        bail!("invalid certificate timestamps");
    };
    let mut bytes = octets.content;
    let mut list = take_prefixed(&mut bytes)?;
    ensure!(
        octets.tag == OCTET_STRING && bytes.is_empty() && !list.is_empty(),
        "invalid certificate timestamps"
    );

    let kept: Vec<u8> = leaf
        .extensions
        .iter()
        .filter(|extension| extension.id != oid::CERTIFICATE_TIMESTAMPS)
        .flat_map(|extension| extension.all.iter().copied())
        .collect();
    let mut fields = Vec::new();
    for field in &leaf.fields {
        if field.tag == 0xa3 {
            fields.extend(der(0xa3, &der(SEQUENCE, &kept)));
        } else {
            fields.extend_from_slice(field.all);
        }
    }
    let precertificate = der(SEQUENCE, &fields);
    let length = u32::try_from(precertificate.len())?.to_be_bytes();
    ensure!(length[0] == 0, "the certificate is too large");

    while !list.is_empty() {
        let mut timestamp = take_prefixed(&mut list)?;
        ensure!(
            take(&mut timestamp, 1)? == [0],
            "unsupported certificate timestamp"
        );
        let log = take(&mut timestamp, 32)?;
        let millis = take(&mut timestamp, 8)?;
        let extensions = take_prefixed(&mut timestamp)?;
        // SHA-256 with ECDSA.
        ensure!(
            take(&mut timestamp, 2)? == [4, 3],
            "unsupported certificate timestamp"
        );
        let signature = take_prefixed(&mut timestamp)?;
        ensure!(timestamp.is_empty(), "invalid certificate timestamp");
        let mut signed = vec![0, 0];
        signed.extend_from_slice(millis);
        signed.extend_from_slice(&[0, 1]);
        signed.extend_from_slice(&Sha256::digest(issuer_key));
        signed.extend_from_slice(&length[1..]);
        signed.extend_from_slice(&precertificate);
        signed.extend_from_slice(&u16::try_from(extensions.len())?.to_be_bytes());
        signed.extend_from_slice(extensions);
        verify_p256(&log_key(&root.ctlogs, log, time)?, &signed, signature)
            .context("the certificate's transparency log timestamp is invalid")?;
    }
    Ok(())
}

/// Check that the certificate names a trusted workflow of `policy`.
fn verify_identity(leaf: &Certificate<'_>, policy: &Policy, time: Timestamp) -> Result<()> {
    const ISSUER: &str = "https://token.actions.githubusercontent.com";
    let claim = |number: u8| -> Result<&[u8]> {
        Ok(leaf
            .extension(&oid::fulcio(number))?
            .map(|extension| extension.value)
            .unwrap_or_default())
    };
    let text = |value: &str| der(UTF8_STRING, value.as_bytes());
    // Claim 1 is the issuer without DER, claim 8 the same as a DER string.
    ensure!(
        claim(1)? == ISSUER.as_bytes() || claim(8)? == text(ISSUER),
        "the attestation was not signed on GitHub Actions"
    );
    let repository = format!("https://github.com/{}", policy.repository);
    for (number, name, expected) in [
        (11, "runner environment", "github-hosted"),
        (12, "source repository", repository.as_str()),
        (15, "source repository ID", policy.repository_id),
        (17, "source repository owner ID", policy.owner_id),
    ] {
        ensure!(
            claim(number)? == text(expected),
            "the attestation's {name} is not {expected}"
        );
    }
    let branch = claim(14)?;
    let (branch, cutoff) = policy
        .refs
        .iter()
        .find(|(trusted, _)| branch == text(trusted))
        .with_context(|| format!("{} did not sign from a trusted branch", policy.repository))?;
    if let Some(cutoff) = cutoff {
        ensure!(
            time <= cutoff.parse::<Timestamp>()?,
            "the attestation was signed from {branch} after {cutoff}"
        );
    }
    let names = match leaf.extension(oid::SUBJECT_ALT_NAME)? {
        Some(extension) => match elements(extension.value)?[..] {
            [list] if list.tag == SEQUENCE => elements(list.content)?,
            _ => Vec::new(),
        },
        None => Vec::new(),
    };
    // `[6]` is a URI.
    let trusted = names.iter().filter(|name| name.tag == 0x86).any(|name| {
        policy.workflows.iter().any(|workflow| {
            name.content == format!("{repository}/.github/workflows/{workflow}@{branch}").as_bytes()
        })
    });
    ensure!(
        trusted,
        "a workflow of {} that does not publish bottles signed the attestation",
        policy.repository
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Real bundles, from brew's own specs.
    const CORE_BUNDLE: &str = include_str!("attestation/fixtures/publish-commit-bottles.json");
    const BACKFILL_BUNDLE: &str = include_str!("attestation/fixtures/backfill.json");
    const GMP: &str = "6647e78fa0031ae48458496a4c46dee645fa8f8dda44d35f3a095627590e77b1";
    const FIGLET: &str = "0ebfa147cd1a513a86323167ab696a94b490dcd215d6685188bc376bf1313953";

    fn job(name: &str, version: &str, rest: &str, sha256: &str) -> BottleJob {
        BottleJob {
            name: name.to_owned(),
            pkg_version: version.to_owned(),
            sha256: sha256.to_owned(),
            urls: Vec::new(),
            manifest: None,
            verify: true,
            file_name: format!("{name}--{version}.{rest}"),
            extra_needles: Vec::new(),
            store_key: None,
        }
    }

    fn rejection(bundle: &str, policy: &Policy) -> String {
        match verify(bundle, policy) {
            Ok(_) => panic!("the bundle was accepted"),
            Err(error) => format!("{error:#}"),
        }
    }

    #[test]
    fn real_bundles_verify_under_their_own_policy_only() {
        for (bundle, policy, other, sha256) in [
            (CORE_BUNDLE, &CORE, &BACKFILL, GMP),
            (
                include_str!("attestation/fixtures/dispatch-rebottle.json"),
                &CORE,
                &BACKFILL,
                "d3a17c017f2a07e9b1fcdbb28a13bcb77a832a13ca822c526ed3d950b579cd41",
            ),
            // Signed from `master` before the branch was renamed.
            (
                include_str!("attestation/fixtures/publish-commit-bottles-master.json"),
                &CORE,
                &BACKFILL,
                "345e99255a69e9cb188a5a8e6bd8e6f50c334830c8a72877fc6b504c95e5cbd1",
            ),
            // Its checkpoint has the `Timestamp:` line of early 2024.
            (
                include_str!("attestation/fixtures/publish-commit-bottles-timestamp.json"),
                &CORE,
                &BACKFILL,
                "29700081d945fb21d977430b0fabefb7e38a53da955ffb2a9b1d28e14203c877",
            ),
            (BACKFILL_BUNDLE, &BACKFILL, &CORE, FIGLET),
            (
                include_str!("attestation/fixtures/backfill-branch.json"),
                &BACKFILL,
                &CORE,
                "6ba926f8aadec9e5c30880ae6e6497d44f9045d1ca1f680baf28e67309bd8ecd",
            ),
        ] {
            let statement = verify(bundle, policy).unwrap();
            statement.attests(sha256, |_| true).unwrap();
            assert!(statement.attests(&"0".repeat(64), |_| true).is_err());
            assert!(rejection(bundle, other).contains("source repository"));
        }
    }

    #[test]
    fn a_bundle_must_name_the_bottle() {
        let gmp = |rest: &str| job("gmp", "6.3.0", rest, GMP);
        verify_bottle(CORE_BUNDLE, &gmp("arm64_linux.bottle.1.tar.gz")).unwrap();
        // An `all` bottle is signed under the names of single systems.
        verify_bottle(CORE_BUNDLE, &gmp("all.bottle.1.tar.gz")).unwrap();
        for wrong in [
            gmp("arm64_tahoe.bottle.1.tar.gz"),
            gmp("arm64_linux.bottle.tar.gz"),
            job("gmp", "6.2.1", "arm64_linux.bottle.1.tar.gz", GMP),
            job("gmp", "6.3.1", "all.bottle.1.tar.gz", GMP),
            job("hello", "2.12.3", "arm64_linux.bottle.1.tar.gz", GMP),
            job("gmp", "6.3.0", "arm64_linux.bottle.1.tar.gz", FIGLET),
        ] {
            assert!(
                verify_bottle(CORE_BUNDLE, &wrong).is_err(),
                "{}",
                wrong.file_name
            );
        }
        // A backfilled bundle names the bottle's URL as well.
        let figlet = job("figlet", "2.2.5", "arm64_ventura.bottle.tar.gz", FIGLET);
        verify_bottle(BACKFILL_BUNDLE, &figlet).unwrap();
        verify_bottle(
            BACKFILL_BUNDLE,
            &job("other", "2.2.5", "x.bottle.tar.gz", FIGLET),
        )
        .unwrap_err();
    }

    /// Every signed or bound part of a bundle, changed by one bit, is refused.
    #[test]
    fn changed_bundles_are_refused() {
        let original: serde_json::Value = serde_json::from_str(CORE_BUNDLE).unwrap();
        let entry = "/verificationMaterial/tlogEntries/0";
        let mut paths: Vec<String> = [
            "/verificationMaterial/certificate/rawBytes",
            "/dsseEnvelope/payload",
            "/dsseEnvelope/signatures/0/sig",
        ]
        .map(str::to_owned)
        .to_vec();
        for field in [
            "logId/keyId",
            "inclusionPromise/signedEntryTimestamp",
            "inclusionProof/rootHash",
            "inclusionProof/hashes/0",
            "canonicalizedBody",
        ] {
            paths.push(format!("{entry}/{field}"));
        }
        for path in paths {
            let bytes = BASE64
                .decode(original.pointer(&path).unwrap().as_str().unwrap())
                .unwrap();
            for position in [0, bytes.len() / 2, bytes.len() - 1] {
                let mut changed = bytes.clone();
                changed[position] ^= 1;
                let mut bundle = original.clone();
                *bundle.pointer_mut(&path).unwrap() = BASE64.encode(changed).into();
                rejection(&bundle.to_string(), &CORE);
            }
        }
        // Numbers and text, and forms Homebrew does not publish.
        for (path, value) in [
            ("/mediaType", serde_json::json!("application/json")),
            ("/dsseEnvelope/payloadType", serde_json::json!("text/plain")),
            ("/dsseEnvelope/signatures", serde_json::json!([])),
            ("/verificationMaterial/tlogEntries", serde_json::json!([])),
            (
                "/verificationMaterial/tlogEntries/0/integratedTime",
                serde_json::json!("1788359622"),
            ),
            (
                "/verificationMaterial/tlogEntries/0/logIndex",
                serde_json::json!("1"),
            ),
            (
                "/verificationMaterial/tlogEntries/0/inclusionProof/treeSize",
                serde_json::json!("1"),
            ),
            (
                "/verificationMaterial/tlogEntries/0/inclusionProof/checkpoint/envelope",
                serde_json::json!("rekor\n\n"),
            ),
        ] {
            let mut bundle = original.clone();
            let slot = bundle.pointer_mut(path).unwrap();
            assert_ne!(*slot, value, "{path}");
            *slot = value;
            rejection(&bundle.to_string(), &CORE);
        }
        let mut bundle = original.clone();
        bundle["extra"] = serde_json::json!(1);
        rejection(&bundle.to_string(), &CORE);
        rejection(&CORE_BUNDLE.replacen('{', r#"{"mediaType":"x","#, 1), &CORE);
        rejection("{}", &CORE);
    }

    /// A certificate that is valid in itself, from another Homebrew bundle,
    /// does not fit this statement and log entry.
    #[test]
    fn parts_of_two_bundles_do_not_mix() {
        let other: serde_json::Value =
            serde_json::from_str(include_str!("attestation/fixtures/dispatch-rebottle.json"))
                .unwrap();
        for part in [
            "/verificationMaterial/certificate",
            "/verificationMaterial/tlogEntries",
            "/dsseEnvelope",
        ] {
            let mut bundle: serde_json::Value = serde_json::from_str(CORE_BUNDLE).unwrap();
            *bundle.pointer_mut(part).unwrap() = other.pointer(part).unwrap().clone();
            rejection(&bundle.to_string(), &CORE);
        }
    }

    #[test]
    fn signatures_after_a_branch_cutoff_are_refused() {
        let expired = Policy {
            refs: &[("refs/heads/main", Some("2026-09-02T14:33:40Z"))],
            ..CORE
        };
        assert!(rejection(CORE_BUNDLE, &expired).contains("after"));
        let current = Policy {
            refs: &[("refs/heads/main", Some("2026-09-02T14:33:41Z"))],
            ..CORE
        };
        verify(CORE_BUNDLE, &current).unwrap();
    }

    #[test]
    fn only_supported_systems_need_a_bundle() {
        let mut config = Config::from_env();
        let job = job("gmp", "6.3.0", "arm64_linux.bottle.1.tar.gz", GMP);
        let manifest = serde_json::json!({"annotations": {}});
        for (os, arch, version, needed) in [
            (crate::config::Os::Linux, Arch::X86_64, None, true),
            (crate::config::Os::Macos, Arch::Arm64, Some((15, 0)), true),
            (crate::config::Os::Macos, Arch::Arm64, Some((14, 6)), false),
            (crate::config::Os::Macos, Arch::X86_64, Some((26, 0)), false),
        ] {
            config.platform.os = os;
            config.platform.arch = arch;
            config.platform.macos_version = version;
            let checked = check(&config, &job, Some(&manifest));
            assert_eq!(checked.is_err(), needed);
            if let Err(error) = checked {
                assert!(
                    error
                        .to_string()
                        .contains("HOMEBREW_NO_VERIFY_ATTESTATIONS")
                );
            }
            // An invalid one is refused everywhere.
            let broken = serde_json::json!({"annotations": {"sh.brew.attestation": "{}"}});
            assert!(check(&config, &job, Some(&broken)).is_err());
        }
    }

    #[test]
    fn inclusion_proofs_follow_rfc_6962() {
        let leaf = |data: &[u8]| -> [u8; 32] {
            Sha256::new()
                .chain_update([0])
                .chain_update(data)
                .finalize()
                .into()
        };
        let node = |left: [u8; 32], right: [u8; 32]| -> [u8; 32] {
            Sha256::new()
                .chain_update([1])
                .chain_update(left)
                .chain_update(right)
                .finalize()
                .into()
        };
        // A tree of three leaves: ((a, b), c).
        let [a, b, c] = [b"a", b"b", b"c"].map(|data| leaf(data));
        let root = Some(node(node(a, b), c));
        assert_eq!(merkle_root(b"a", 0, 3, &[b, c]), root);
        assert_eq!(merkle_root(b"b", 1, 3, &[a, c]), root);
        assert_eq!(merkle_root(b"c", 2, 3, &[node(a, b)]), root);
        assert_eq!(merkle_root(b"a", 0, 1, &[]), Some(a));
        assert_eq!(merkle_root(b"a", 0, 3, &[b]), None);
        assert_eq!(merkle_root(b"a", 0, 1, &[b]), None);
        assert_eq!(merkle_root(b"a", 3, 3, &[b, c]), None);
        assert_eq!(merkle_root(b"a", 0, 0, &[]), None);
    }
}
