use std::fs::{self, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use openssl::asn1::Asn1Time;
use openssl::bn::{BigNum, MsbOption};
use openssl::hash::MessageDigest;
use openssl::pkey::PKey;
use openssl::rsa::Rsa;
use openssl::x509::{
    X509, X509NameBuilder,
    extension::{BasicConstraints, ExtendedKeyUsage, KeyUsage},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::Workspace;

const IDENTITY: &str = "identity.json";
const TRUSTED: &str = "trusted.json";
const OUTGOING: &str = "outgoing.json";
const SETTINGS_LIMIT: u64 = 16 * 1024 * 1024;
const OUTGOING_LIMIT: u64 = 31 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum Request {
    Load {
        directory: PathBuf,
    },
    SaveTrusted {
        directory: PathBuf,
        settings: Value,
    },
    PairDetails {
        local: String,
        peer: String,
        name: String,
    },
    TrustPeer {
        directory: PathBuf,
        settings: Value,
        peer: String,
        name: String,
        endpoint: Option<PeerEndpoint>,
    },
    LoadOutgoing {
        directory: PathBuf,
    },
    SaveOutgoing {
        directory: PathBuf,
        transfers: Vec<Map<String, Value>>,
    },
}

#[derive(Deserialize, Serialize)]
pub struct PeerEndpoint {
    addresses: Vec<String>,
    port: u16,
}

#[derive(Deserialize, Serialize)]
struct Identity {
    key: String,
    cert: String,
}

pub fn execute(request: Request) -> io::Result<Value> {
    match request {
        Request::Load { directory } => {
            if !directory.is_absolute() {
                return Err(invalid("Invalid nearby profile directory"));
            }
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&directory)?;
            let profile = Workspace::open(&directory)?;
            let identity = load_identity(&profile)?;
            let certificate = X509::from_pem(identity.cert.as_bytes())
                .map_err(|_| invalid("Invalid nearby device certificate"))?;
            let key = PKey::private_key_from_pem(identity.key.as_bytes())
                .map_err(|_| invalid("Invalid nearby device key"))?;
            if !certificate.public_key()?.public_eq(&key) {
                return Err(invalid("Nearby device certificate and key do not match"));
            }
            let id = format!("{:x}", Sha256::digest(certificate.to_der()?));
            let mut data = json!({ "identity": identity, "id": id });
            if let Some(settings) = read_settings(&profile)? {
                data["settings"] = settings;
            }
            Ok(data)
        }
        Request::SaveTrusted {
            directory,
            settings,
        } => {
            check_settings(&settings)?;
            let profile = Workspace::open(&directory)?;
            replace_private(&profile, TRUSTED, &settings, SETTINGS_LIMIT)?;
            Ok(Value::Null)
        }
        Request::PairDetails { local, peer, name } => {
            check_fingerprint(&local)?;
            check_fingerprint(&peer)?;
            check_peer_name(&name)?;
            let mut fingerprints = [local, peer];
            fingerprints.sort_unstable();
            let hash = format!("{:X}", Sha256::digest(fingerprints.join(":")));
            let code = format!("{} {} {}", &hash[0..4], &hash[4..8], &hash[8..12]);
            Ok(json!({ "name": name, "code": code }))
        }
        Request::TrustPeer {
            directory,
            mut settings,
            peer,
            name,
            endpoint,
        } => {
            check_fingerprint(&peer)?;
            check_peer_name(&name)?;
            check_settings(&settings)?;
            let trusted = settings["trusted"]
                .as_object_mut()
                .expect("validated trusted settings");
            let record = match trusted.entry(peer) {
                serde_json::map::Entry::Occupied(entry) => entry.into_mut(),
                serde_json::map::Entry::Vacant(entry) => {
                    let paired = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_err(io::Error::other)?
                        .as_millis() as u64;
                    entry.insert(json!({ "name": name, "autoAccept": false, "paired": paired }))
                }
            };
            if let Some(endpoint) = endpoint
                && record.get("endpoint").is_none()
            {
                let fields = record
                    .as_object_mut()
                    .ok_or_else(|| invalid("Invalid trusted device"))?;
                fields.insert("endpoint".into(), serde_json::to_value(endpoint)?);
            }
            let record = record.clone();
            let profile = Workspace::open(&directory)?;
            replace_private(&profile, TRUSTED, &settings, SETTINGS_LIMIT)?;
            Ok(record)
        }
        Request::LoadOutgoing { directory } => {
            let profile = Workspace::open(&directory)?;
            let mut transfers: Vec<Map<String, Value>> =
                read(&profile, OUTGOING, OUTGOING_LIMIT)?.unwrap_or_default();
            for transfer in &mut transfers {
                if matches!(
                    transfer.get("status").and_then(Value::as_str),
                    Some("preparing" | "sending" | "waiting")
                ) {
                    transfer.insert("status".into(), json!("interrupted"));
                }
            }
            Ok(json!(transfers))
        }
        Request::SaveOutgoing {
            directory,
            transfers,
        } => {
            let profile = Workspace::open(&directory)?;
            replace_private(&profile, OUTGOING, &transfers, OUTGOING_LIMIT)?;
            Ok(Value::Null)
        }
    }
}

pub(crate) fn read_settings(profile: &Workspace) -> io::Result<Option<Value>> {
    let settings = read::<Value>(profile, TRUSTED, SETTINGS_LIMIT)?;
    if let Some(settings) = &settings {
        check_settings(settings)?;
    }
    Ok(settings)
}

fn check_fingerprint(value: &str) -> io::Result<()> {
    if value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        Ok(())
    } else {
        Err(invalid("Invalid Nearby device identity"))
    }
}

fn check_peer_name(name: &str) -> io::Result<()> {
    if name.encode_utf16().count() <= 80
        && !name
            .trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
            .is_empty()
        && !name.bytes().any(|b| matches!(b, 0..=31 | 127))
    {
        Ok(())
    } else {
        Err(invalid("Invalid device name"))
    }
}

fn replace_private(
    profile: &Workspace,
    name: &str,
    value: &impl Serialize,
    limit: u64,
) -> io::Result<()> {
    let destination = profile.descriptor_path().join(name);
    match fs::symlink_metadata(&destination) {
        Ok(info) if !info.is_file() => {
            return Err(invalid("Nearby profile entry must be a regular file"));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    write_private(profile, value, limit)?
        .persist(destination)
        .map_err(|error| error.error)?;
    profile.directory.sync_all()
}

fn check_settings(settings: &Value) -> io::Result<()> {
    if settings["name"].is_string() && settings["trusted"].is_object() {
        Ok(())
    } else {
        Err(invalid("Invalid nearby settings"))
    }
}

fn load_identity(profile: &Workspace) -> io::Result<Identity> {
    const LIMIT: u64 = 64 * 1024;
    if let Some(identity) = read(profile, IDENTITY, LIMIT)? {
        return Ok(identity);
    }
    let identity = new_identity()?;
    let destination = profile.descriptor_path().join(IDENTITY);
    match write_private(profile, &identity, LIMIT)?.persist_noclobber(destination) {
        Ok(_) => {
            profile.directory.sync_all()?;
            Ok(identity)
        }
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            read(profile, IDENTITY, LIMIT)?
                .ok_or_else(|| invalid("Nearby identity disappeared during initialization"))
        }
        Err(error) => Err(error.error),
    }
}

fn new_identity() -> io::Result<Identity> {
    let key = PKey::from_rsa(Rsa::generate(2048)?)?;
    let mut name = X509NameBuilder::new()?;
    name.append_entry_by_text("CN", "Airdrop nearby")?;
    let name = name.build();
    let mut serial = BigNum::new()?;
    serial.rand(128, MsbOption::ONE, false)?;
    let serial = serial.to_asn1_integer()?;
    let issued = Asn1Time::days_from_now(0)?;
    let expires = Asn1Time::from_str_x509("21260101000000Z")?;
    let mut certificate = X509::builder()?;
    certificate.set_version(2)?;
    certificate.set_subject_name(&name)?;
    certificate.set_issuer_name(&name)?;
    certificate.set_serial_number(&serial)?;
    certificate.set_not_before(&issued)?;
    certificate.set_not_after(&expires)?;
    certificate.set_pubkey(&key)?;
    certificate.append_extension(BasicConstraints::new().critical().build()?)?;
    certificate.append_extension(
        KeyUsage::new()
            .digital_signature()
            .key_encipherment()
            .build()?,
    )?;
    certificate.append_extension(
        ExtendedKeyUsage::new()
            .server_auth()
            .client_auth()
            .build()?,
    )?;
    certificate.sign(&key, MessageDigest::sha256())?;

    let pem = |bytes: Vec<u8>| {
        String::from_utf8(bytes).map_err(|_| invalid("Could not encode nearby identity"))
    };
    Ok(Identity {
        key: pem(key.private_key_to_pem_pkcs8()?)?,
        cert: pem(certificate.build().to_pem()?)?,
    })
}

fn read<T: DeserializeOwned>(profile: &Workspace, name: &str, limit: u64) -> io::Result<Option<T>> {
    let file = match profile.open_regular_file(name) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(invalid("Nearby profile is too large"));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| invalid("Invalid nearby profile data"))
}

fn write_private(
    profile: &Workspace,
    value: &impl Serialize,
    limit: u64,
) -> io::Result<NamedTempFile> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() as u64 > limit {
        return Err(invalid("Nearby profile is too large"));
    }
    let mut file = tempfile::Builder::new()
        .prefix(".airdrop-peer-")
        .permissions(Permissions::from_mode(0o600))
        .tempfile_in(profile.descriptor_path())?;
    file.write_all(&bytes)?;
    file.as_file().sync_all()?;
    Ok(file)
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
