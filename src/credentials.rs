//! Stores the mail.com password, and the key for two-factor codes if there is one,
//! encrypted with a generated bridge password.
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

use crate::two_factor::SetupKey;

#[derive(Serialize, Deserialize)]
pub struct AuthFile {
    version: u32,
    pub username: String,
    #[serde(flatten)]
    password: Sealed,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    two_factor: Option<Sealed>,
}

#[derive(Serialize, Deserialize)]
struct Sealed {
    nonce: String,
    ciphertext: String,
}

/// What it takes to log in to mail.com, besides the address.
#[derive(Clone)]
pub struct Secrets {
    pub password: String,
    pub setup_key: Option<SetupKey>,
}

impl From<&str> for Secrets {
    fn from(password: &str) -> Self {
        Self {
            password: password.to_owned(),
            setup_key: None,
        }
    }
}

pub fn default_path() -> Result<PathBuf> {
    let base = dirs::config_dir().ok_or_else(|| anyhow!("cannot find the config directory"))?;
    Ok(base.join("mailcom-bridge").join("auth.json"))
}

impl AuthFile {
    /// Encrypts `secrets` and returns the file together with the new bridge password.
    pub fn create(username: &str, secrets: &Secrets) -> Result<(Self, String)> {
        let key: [u8; 32] = rand::random();
        let two_factor = match &secrets.setup_key {
            Some(k) => Some(Sealed::new(&key, k.as_str(), &two_factor_label(username))?),
            None => None,
        };
        let file = Self {
            version: 1,
            username: username.to_owned(),
            password: Sealed::new(&key, &secrets.password, username)?,
            two_factor,
        };
        Ok((file, B64.encode(key)))
    }

    /// Returns the secrets, or `None` if the bridge password is wrong.
    pub fn unlock(&self, bridge_password: &str) -> Option<Secrets> {
        let key: [u8; 32] = B64.decode(bridge_password.trim()).ok()?.try_into().ok()?;
        let setup_key = match &self.two_factor {
            Some(sealed) => {
                let text = sealed.open(&key, &two_factor_label(&self.username))?;
                Some(SetupKey::parse(&text).ok()?)
            }
            None => None,
        };
        Some(Secrets {
            password: self.password.open(&key, &self.username)?,
            setup_key,
        })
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

impl Sealed {
    /// `label` says what `text` is, so that nothing can be swapped in the file.
    fn new(key: &[u8; 32], text: &str, label: &str) -> Result<Self> {
        let nonce: [u8; 12] = rand::random();
        let ciphertext = cipher(key)
            .encrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: text.as_bytes(),
                    aad: label.as_bytes(),
                },
            )
            .map_err(|_| anyhow!("could not encrypt the credentials"))?;
        Ok(Self {
            nonce: B64.encode(nonce),
            ciphertext: B64.encode(ciphertext),
        })
    }

    fn open(&self, key: &[u8; 32], label: &str) -> Option<String> {
        let nonce: [u8; 12] = B64.decode(&self.nonce).ok()?.try_into().ok()?;
        let ciphertext = B64.decode(&self.ciphertext).ok()?;
        let plain = cipher(key)
            .decrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: &ciphertext,
                    aad: label.as_bytes(),
                },
            )
            .ok()?;
        String::from_utf8(plain).ok()
    }
}

fn two_factor_label(username: &str) -> String {
    format!("two-factor key of {username}")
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
        let (file, bridge) = AuthFile::create("someone@example.com", &"pässword".into()).unwrap();
        let secrets = file.unlock(&bridge).unwrap();
        assert_eq!(secrets.password, "pässword");
        assert!(secrets.setup_key.is_none());
        let (_, other) = AuthFile::create("someone@example.com", &"x".into()).unwrap();
        for wrong in [&other, "not base64 !", ""] {
            assert!(file.unlock(wrong).is_none());
        }
    }

    #[test]
    fn username_is_authenticated() {
        let (mut file, bridge) = AuthFile::create("a@example.com", &"pw".into()).unwrap();
        file.username = "b@example.com".into();
        assert!(file.unlock(&bridge).is_none());
    }

    #[test]
    fn keeps_the_two_factor_key_apart_from_the_password() {
        const KEY: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        let secrets = Secrets {
            password: "GEZDGNBVGY3TQOJQ".into(),
            setup_key: Some(SetupKey::parse(KEY).unwrap()),
        };
        let (file, bridge) = AuthFile::create("a@example.com", &secrets).unwrap();
        let text = serde_json::to_string(&file).unwrap();
        assert!(!text.contains(KEY));
        let mut file: AuthFile = serde_json::from_str(&text).unwrap();
        let opened = file.unlock(&bridge).unwrap();
        assert_eq!(opened.password, secrets.password);
        assert_eq!(opened.setup_key.unwrap().as_str(), KEY);

        std::mem::swap(&mut file.password, file.two_factor.as_mut().unwrap());
        assert!(file.unlock(&bridge).is_none(), "swapped entries");
    }

    #[test]
    fn reads_files_from_before_two_factor_support() {
        let (file, bridge) = AuthFile::create("a@example.com", &"pw".into()).unwrap();
        let json = serde_json::to_value(&file).unwrap();
        let mut names: Vec<_> = json.as_object().unwrap().keys().cloned().collect();
        names.sort();
        assert_eq!(names, ["ciphertext", "nonce", "username", "version"]);
        let file: AuthFile = serde_json::from_value(json).unwrap();
        assert_eq!(file.unlock(&bridge).unwrap().password, "pw");
    }

    #[test]
    fn saved_file_is_private_and_has_no_plaintext() {
        let dir = std::env::temp_dir().join(format!("mcb-cred-{}", rand::random::<u64>()));
        let path = dir.join("auth.json");
        let (file, bridge) = AuthFile::create("a@example.com", &"hunter2-plain".into()).unwrap();
        file.save(&path).unwrap();
        file.save(&path).unwrap(); // overwriting works
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("hunter2") && !text.contains(&bridge));
        let secrets = AuthFile::load(&path).unwrap().unlock(&bridge).unwrap();
        assert_eq!(secrets.password, "hunter2-plain");
        fs::remove_dir_all(&dir).unwrap();
    }
}
