use std::io::{self, Read};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::Workspace;

#[derive(Clone, Serialize)]
pub struct Subscription {
    generation: Uuid,
    value: Value,
}

pub struct Store {
    directory: Workspace,
    records: Vec<Subscription>,
}

impl Store {
    pub fn open(path: &Path) -> io::Result<Self> {
        let directory = Workspace::open(path)?;
        // Preserve the existing JSON array. Generations are process-local
        // tokens used to distinguish simultaneous refresh and expiry.
        let records = match directory.open_file("subscriptions.json") {
            Ok(mut file) => {
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                serde_json::from_slice::<Vec<Value>>(&bytes).unwrap_or_default()
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        }
        .into_iter()
        .filter(valid)
        .map(subscription)
        .collect();
        Ok(Self { directory, records })
    }

    pub fn list(&self) -> &[Subscription] {
        &self.records
    }

    pub fn find(&self, generation: Uuid) -> Option<Value> {
        self.records
            .iter()
            .find(|record| record.generation == generation)
            .map(|record| record.value.clone())
    }

    pub fn upsert(&mut self, value: Value) -> io::Result<()> {
        if !valid(&value) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid push subscription",
            ));
        }
        let mut next = self.records.clone();
        let index = next
            .iter()
            .position(|record| record.value["endpoint"] == value["endpoint"]);
        let record = subscription(value);
        if let Some(index) = index {
            next[index] = record;
        } else {
            next.push(record);
        }
        self.save(next)
    }

    pub fn expire(&mut self, generation: &str) -> io::Result<()> {
        let id = Uuid::parse_str(generation).map_err(io::Error::other)?;
        let next: Vec<_> = self
            .records
            .iter()
            .filter(|record| record.generation != id)
            .cloned()
            .collect();
        if next.len() != self.records.len() {
            self.save(next)?;
        }
        Ok(())
    }

    fn save(&mut self, next: Vec<Subscription>) -> io::Result<()> {
        let directory: PathBuf = self.directory.descriptor_path();
        let mut temp = tempfile::Builder::new()
            .prefix(".subscriptions-")
            .tempfile_in(&directory)?;
        serde_json::to_writer_pretty(
            &mut temp,
            &next.iter().map(|record| &record.value).collect::<Vec<_>>(),
        )?;
        temp.as_file().sync_all()?;
        temp.persist(directory.join("subscriptions.json"))
            .map_err(|error| error.error)?;
        self.records = next;
        Ok(())
    }
}

fn subscription(value: Value) -> Subscription {
    Subscription {
        value,
        generation: Uuid::new_v4(),
    }
}

fn valid(value: &Value) -> bool {
    let Some(endpoint) = value["endpoint"].as_str() else {
        return false;
    };
    if endpoint.encode_utf16().count() > 4096
        || !url::Url::parse(endpoint).is_ok_and(|url| url.scheme() == "https")
    {
        return false;
    }
    let decoder = GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(DecodePaddingMode::Indifferent),
    );
    [("p256dh", 65), ("auth", 16)]
        .into_iter()
        .all(|(field, length)| {
            let Some(key) = value["keys"][field].as_str() else {
                return false;
            };
            let raw = key.trim_end_matches('=');
            !raw.is_empty()
                && key.len() - raw.len() <= 2
                && raw
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
                && decoder.decode(raw).is_ok_and(|bytes| bytes.len() == length)
        })
}
