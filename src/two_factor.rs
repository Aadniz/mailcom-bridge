//! Makes the codes that an authenticator app shows for two-factor authentication.

use anyhow::{Result, anyhow, bail};
use totp_rs::{Builder, Secret, Totp};

/// The key that mail.com shows once, under the QR code, when setting up an
/// authenticator app. Not to be confused with the "secret key" that it hands out
/// as a PDF, which only turns two-factor authentication off.
#[derive(Clone)]
pub struct SetupKey {
    text: String,
    totp: Totp,
}

impl SetupKey {
    /// Accepts the key itself or an `otpauth://` address, which is what the QR code holds.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        // Errors never repeat what was entered, because they may end up in a log.
        let bad = || {
            anyhow!(
                "this is not a setup key for authenticator apps (mail.com's \"secret key\" from \
                 the PDF is something else, and so are the six-digit codes)"
            )
        };
        let (text, totp) = if text.starts_with("otpauth:") {
            let totp = Totp::from_url_unchecked(text).map_err(|_| bad())?;
            (text.to_owned(), totp)
        } else {
            let key: String = text.split_whitespace().collect();
            let key = key.trim_end_matches('=').to_ascii_uppercase();
            let secret = Secret::try_from_base32(&key).map_err(|_| bad())?;
            (key, Builder::new().with_secret(secret).build_noncompliant())
        };
        // Many sites use keys of 80 bits, which is less than the standard asks for.
        if totp.secret().as_bytes().len() < 10 {
            return Err(bad());
        }
        if !(6..=8).contains(&totp.digits()) || totp.step() == 0 {
            bail!("this setup key asks for a kind of code that is not supported");
        }
        Ok(Self { text, totp })
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// The code at a time in seconds since 1970, and when the next one starts.
    pub fn code(&self, time: u64) -> (String, u64) {
        (
            self.totp.generate(time).to_string(),
            self.totp.next_step(time),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The key of the examples in RFC 6238.
    const KEY: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";

    #[test]
    fn makes_the_codes_of_the_standard() {
        let key = SetupKey::parse(KEY).unwrap();
        // The RFC lists eight digits; six-digit codes are their endings.
        for (time, code) in [
            (59, "287082"),
            (1111111109, "081804"),
            (1111111111, "050471"),
            (1234567890, "005924"),
            (2000000000, "279037"),
        ] {
            assert_eq!(key.code(time).0, code);
        }
        assert_eq!((key.code(59).1, key.code(60).1), (60, 90));
        let url = format!("otpauth://totp/x:y?secret={KEY}&digits=8&period=30&issuer=x");
        assert_eq!(SetupKey::parse(&url).unwrap().code(59).0, "94287082");
    }

    #[test]
    fn accepts_the_usual_ways_to_write_a_key() {
        let spaced = " gezd gnbv gy3t qojq gezd gnbv gy3t qojq\n";
        for text in [spaced, &format!("{KEY}===")] {
            let key = SetupKey::parse(text).unwrap();
            assert_eq!((key.as_str(), key.code(59).0.as_str()), (KEY, "287082"));
        }
        assert!(SetupKey::parse("GEZDGNBVGY3TQOJQ").is_ok(), "80 bits");
    }

    #[test]
    fn refuses_other_things_without_repeating_them() {
        for text in [
            "",
            "234567",
            "XXX33-44yyy-88ZZ8-5aaa5",
            "ABCDE-FGHIJ-KLMNO-PQRST",
            "otpauth://hotp/x?secret=GEZDGNBVGY3TQOJQ",
            "otpauth://totp/x?secret=GEZDGNBVGY3TQOJQ&period=0",
            "otpauth://totp/x?secret=GEZDGNBVGY3TQOJQ&digits=20",
            "otpauth://totp/x?secret=GEZD",
            "otpauth://totp/x",
        ] {
            let error = SetupKey::parse(text).err().expect(text).to_string();
            assert!(text.is_empty() || !error.contains(text), "{error}");
        }
    }
}
