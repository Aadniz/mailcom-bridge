//! Stores the mail.com password encrypted with a generated bridge password.
//!
//! The bridge password is a random 256-bit key. It is shown once, goes into the
//! mail client, and is never written to disk. Decrypting successfully is what
//! proves that a client knows it.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct AuthFile {
    version: u32,
    pub username: String,
    nonce: String,
    ciphertext: String,
}

pub fn default_path() -> Result<PathBuf> {
    let base = dirs::config_dir().ok_or_else(|| anyhow!("cannot find the config directory"))?;
    Ok(base.join("mailcom-bridge").join("auth.json"))
}

impl AuthFile {
    /// Encrypts `password` and returns the file together with the new bridge password.
    pub fn create(username: &str, password: &str) -> Result<(Self, String)> {
        let key: [u8; 32] = rand::random();
        let nonce: [u8; 12] = rand::random();
        let ciphertext = cipher(&key)
            .encrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: password.as_bytes(),
                    aad: username.as_bytes(),
                },
            )
            .map_err(|_| anyhow!("could not encrypt the password"))?;
        let file = Self {
            version: 1,
            username: username.to_owned(),
            nonce: B64.encode(nonce),
            ciphertext: B64.encode(ciphertext),
        };
        Ok((file, B64.encode(key)))
    }

    /// Returns the mail.com password, or `None` if the bridge password is wrong.
    pub fn unlock(&self, bridge_password: &str) -> Option<String> {
        let key: [u8; 32] = B64.decode(bridge_password.trim()).ok()?.try_into().ok()?;
        let nonce: [u8; 12] = B64.decode(&self.nonce).ok()?.try_into().ok()?;
        let ciphertext = B64.decode(&self.ciphertext).ok()?;
        let plain = cipher(&key)
            .decrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: &ciphertext,
                    aad: self.username.as_bytes(),
                },
            )
            .ok()?;
        String::from_utf8(plain).ok()
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).with_context(|| {
            format!(
                "cannot read {} (run `mailcom-bridge auth` first)",
                path.display()
            )
        })?;
        let file: Self = serde_json::from_str(&text)
            .with_context(|| format!("{} is damaged", path.display()))?;
        if file.version != 1 {
            bail!(
                "{} has unsupported version {}",
                path.display(),
                file.version
            );
        }
        Ok(file)
    }

    /// Writes to a temporary file first so a crash cannot leave a half-written one.
    pub fn save(&self, path: &Path) -> Result<()> {
        let dir = path
            .parent()
            .ok_or_else(|| anyhow!("bad credentials path"))?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let tmp = path.with_extension("json.tmp");
        let _ = fs::remove_file(&tmp);
        let mut out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        out.write_all(&serde_json::to_vec_pretty(self)?)?;
        out.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    }
}

fn cipher(key: &[u8; 32]) -> ChaCha20Poly1305 {
    ChaCha20Poly1305::new(&Key::from(*key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn round_trip_and_wrong_password() {
        let (file, bridge) = AuthFile::create("someone@example.com", "pässword").unwrap();
        assert_eq!(file.unlock(&bridge).as_deref(), Some("pässword"));
        let (_, other) = AuthFile::create("someone@example.com", "x").unwrap();
        assert_eq!(file.unlock(&other), None);
        assert_eq!(file.unlock("not base64 !"), None);
        assert_eq!(file.unlock(""), None);
    }

    #[test]
    fn username_is_authenticated() {
        let (mut file, bridge) = AuthFile::create("a@example.com", "pw").unwrap();
        file.username = "b@example.com".into();
        assert_eq!(file.unlock(&bridge), None);
    }

    #[test]
    fn saved_file_is_private_and_has_no_plaintext() {
        let dir = std::env::temp_dir().join(format!("mcb-cred-{}", rand::random::<u64>()));
        let path = dir.join("auth.json");
        let (file, bridge) = AuthFile::create("a@example.com", "hunter2-plain").unwrap();
        file.save(&path).unwrap();
        file.save(&path).unwrap(); // overwriting works
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("hunter2") && !text.contains(&bridge));
        assert_eq!(
            AuthFile::load(&path).unwrap().unlock(&bridge).as_deref(),
            Some("hunter2-plain")
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
