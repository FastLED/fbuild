//! FastLED HTTP OTA. The CLI keeps credentials local and uses the daemon for builds.
use fbuild_core::path::NormalizedPath;
use std::path::Path;
use std::time::Duration;

use fbuild_core::{FbuildError, Result};
use reqwest::{Client, RequestBuilder, StatusCode, Url};

pub struct Target {
    url: Url,
    user: String,
    password: Option<String>,
    client: Client,
}

fn error(message: impl Into<String>) -> FbuildError {
    FbuildError::DeployFailed(message.into())
}

fn network_error(err: reqwest::Error) -> FbuildError {
    error(format!("OTA request failed: {}", err.without_url()))
}

impl Target {
    pub fn new(url: &str, user: Option<String>, password: Option<String>) -> Result<Self> {
        let mut url = Url::parse(url).map_err(|_| error("Expected an HTTP(S) OTA URL"))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || !matches!(url.path(), "/" | "/update")
        {
            return Err(error(
                "Use an HTTP(S) device URL without credentials, query or fragment",
            ));
        }
        url.set_path("/");
        let user = user.unwrap_or_else(|| "admin".to_owned());
        if user.is_empty() || user.contains(':') {
            return Err(error("Expected a nonempty OTA username without ':'"));
        }
        Ok(Self {
            url,
            user,
            password,
            client: fbuild_core::http::device_client().map_err(network_error)?,
        })
    }

    fn authorize(&self, request: RequestBuilder) -> RequestBuilder {
        match &self.password {
            Some(password) => request.basic_auth(&self.user, Some(password)),
            None => request,
        }
    }

    async fn probe(&self) -> Result<StatusCode> {
        let response = self
            .authorize(self.client.get(self.url.clone()))
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .map_err(network_error)?;
        Ok(response.status())
    }

    /// Check authentication before sending any firmware. Never replay an update.
    pub async fn authenticate(&self) -> Result<bool> {
        let status = self.probe().await?;
        if status == StatusCode::UNAUTHORIZED && self.password.is_none() {
            return Ok(false);
        }
        if !status.is_success() {
            return Err(error(format!("OTA preflight failed: HTTP {status}")));
        }
        Ok(true)
    }

    pub async fn upload(&self, image: Vec<u8>) -> Result<()> {
        let mut url = self.url.clone();
        url.set_path("/update");
        let response = self
            .authorize(self.client.post(url))
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(image)
            .send()
            .await
            .map_err(network_error)?;
        let status = response.status();
        if status != StatusCode::OK {
            return Err(error(format!("OTA upload rejected: HTTP {status}")));
        }
        if response.bytes().await.map_err(network_error)?.as_ref() != b"OK" {
            return Err(error("Expected FastLED OTA acknowledgement (OK)"));
        }
        Ok(())
    }

    pub async fn wait_for_reconnect(&self) -> Result<()> {
        // FastLED waits one second after sending OK before restarting.
        tokio::time::sleep(Duration::from_secs(3)).await;
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                if self.probe().await.is_ok_and(|status| status.is_success()) {
                    return;
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        })
        .await
        .map_err(|_| error("OTA upload accepted but device did not reconnect within 60s"))
    }
}

pub fn existing_image(project: &Path, environment: Option<&str>) -> Result<NormalizedPath> {
    let config;
    let env = match environment {
        Some(name) => name,
        None => {
            config = fbuild_config::PlatformIOConfig::from_path(&project.join("platformio.ini"))?;
            config
                .get_default_environment()
                .ok_or_else(|| error("Specify the OTA environment with -e"))?
        }
    };
    fbuild_paths::find_firmware(project, env, Some("firmware.bin"))
        .map(NormalizedPath::from)
        .ok_or_else(|| {
            error(format!(
                "No firmware.bin for {env}. Build before using --skip-build"
            ))
        })
}

pub async fn read_image(path: &Path) -> Result<Vec<u8>> {
    if path.extension().is_none_or(|ext| ext != "bin") {
        return Err(error("OTA requires an ESP application .bin file"));
    }
    let image = fbuild_core::fs::read(path).await?;
    if image.len() < 24 || image[0] != 0xe9 {
        return Err(error("Invalid ESP application image"));
    }
    for name in ["partitions.bin", "partition-table.bin"] {
        match fbuild_core::fs::read(path.with_file_name(name)).await {
            Ok(table) => {
                validate_slots(&table, image.len())?;
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(image)
}

// ESP-IDF partition records are 32 bytes, terminated by a checksum or erased flash.
fn validate_slots(table: &[u8], size: usize) -> Result<()> {
    let mut slots = [0; 16];
    let mut metadata = false;
    for record in table
        .as_chunks::<32>()
        .0
        .iter()
        .take_while(|r| r.starts_with(&[0xaa, 0x50]))
    {
        match (record[2], record[3]) {
            (1, 0) => metadata = true,
            (0, subtype @ 0x10..=0x1f) => {
                slots[usize::from(subtype - 0x10)] =
                    u32::from_le_bytes([record[8], record[9], record[10], record[11]]) as usize;
            }
            _ => {}
        }
    }
    if !metadata || slots[..2].contains(&0) {
        return Err(error(
            "OTA needs otadata, ota_0 and ota_1. Provision an OTA layout over USB first",
        ));
    }
    if slots.iter().any(|slot| *slot != 0 && size > *slot) {
        return Err(error("Firmware exceeds the OTA application slot size"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ota_requires_metadata_and_room_in_both_slots() {
        let mut records = [[0u8; 32]; 3];
        for (record, (kind, subtype, size)) in
            records
                .iter_mut()
                .zip([(0, 16, 256u32), (0, 17, 128), (1, 0, 8192)])
        {
            record[..4].copy_from_slice(&[0xaa, 0x50, kind, subtype]);
            record[8..12].copy_from_slice(&size.to_le_bytes());
        }
        assert!(validate_slots(records.as_flattened(), 128).is_ok());
        assert!(validate_slots(records.as_flattened(), 129).is_err());
        assert!(validate_slots(records[..2].as_flattened(), 128).is_err());
        assert!(validate_slots(records[1..].as_flattened(), 128).is_err());
    }

    #[test]
    fn ota_rejects_embedded_credentials_without_logging_them() {
        for url in [
            "http://admin:secret@localhost",
            "http://localhost/?token=secret",
        ] {
            let err = Target::new(url, None, None).err().unwrap();
            assert!(!err.to_string().contains("secret"));
        }
    }

    #[test]
    fn ota_distinguishes_open_and_empty_password() {
        let request = |user, password| {
            let device = Target::new("http://localhost", user, password).unwrap();
            device
                .authorize(device.client.get(device.url.clone()))
                .build()
                .unwrap()
        };
        let auth = reqwest::header::AUTHORIZATION;
        assert!(!request(None, None).headers().contains_key(&auth));
        assert_eq!(
            request(None, Some(String::new())).headers()[&auth],
            "Basic YWRtaW46"
        );
        assert_eq!(
            request(Some("foo".into()), Some("bar".into())).headers()[&auth],
            "Basic Zm9vOmJhcg=="
        );
    }
}
