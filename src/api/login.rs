//! Logs in through mail.com's normal login form.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::Response;
use reqwest::cookie::{CookieStore, Jar};
use reqwest::header::{LOCATION, ORIGIN, REFERER};
use tracing::debug;
use url::Url;

use super::{ApiError, Endpoints, Result, page, success};
use crate::credentials::Secrets;
use crate::two_factor::SetupKey;

const MAX_HOPS: usize = 12;
/// A code may have expired on its way, or have been used just before. The one after
/// it has neither problem, so if that is rejected too, more will not help.
const MAX_CODES: usize = 2;

pub(super) struct Session {
    pub http: reqwest::Client,
    pub cookies: Arc<Jar>,
    pub sid: String,
    pub landing: Url,
    /// Whether token requests must say that they belong to the webmail page.
    pub send_origin: bool,
}

impl Session {
    /// Names (never values) of the cookies that would be sent to `url`.
    pub fn cookie_summary(&self, url: &Url) -> String {
        let header = self.cookies.cookies(url);
        let header = header
            .as_ref()
            .and_then(|h| h.to_str().ok())
            .unwrap_or_default();
        let names: Vec<_> = header
            .split("; ")
            .filter_map(|c| Some(c.split_once('=')?.0))
            .collect();
        let names = if names.is_empty() {
            "none".into()
        } else {
            names.join(", ")
        };
        format!("cookies for {}: {names}", host(url))
    }
}

pub(super) async fn log_in(ep: &Endpoints, username: &str, secrets: &Secrets) -> Result<Session> {
    let cookies = Arc::new(Jar::default());
    let http = ep.http_client(cookies.clone())?;
    let (home, html) = open_home(ep, &http).await?;
    let form = page::login_form(&html)
        .ok_or_else(|| ApiError::LoginBlocked("no login form on the home page".into()))?;
    let action = home.join(&form.action).map_err(|_| bad_address())?;
    ep.check(&action)?;

    let mut fields = form.hidden;
    fields.push(("username".into(), username.into()));
    fields.push(("password".into(), secrets.password.clone()));
    let mut codes = Codes::new(secrets.setup_key.as_ref());
    let mut url = action.clone();
    let mut answer = http.post(action).form(&fields).send().await?;

    for _ in 0..MAX_HOPS {
        debug!(
            "login: {} from {}{}",
            answer.status(),
            host(&url),
            url.path()
        );
        let next = match redirect_target(&url, &answer)? {
            Some(next) => next,
            None => {
                let html = success(answer, "logging in")?.text().await?;
                if let Some(form) = page::code_form(&html) {
                    let action = url.join(&form.action).map_err(|_| bad_address())?;
                    ep.check(&action)?;
                    let mut fields = form.fields;
                    fields.push((form.code_field, codes.next().await?));
                    // What browsers send along with a form.
                    let origin = url.origin().ascii_serialization();
                    answer = http
                        .post(action.clone())
                        .header(REFERER, format!("{origin}/"))
                        .header(ORIGIN, origin)
                        .form(&fields)
                        .send()
                        .await?;
                    url = action;
                    continue;
                }
                let Some(next) = page::redirect_url(&html) else {
                    return Err(ApiError::LoginBlocked(describe(&url, &html)));
                };
                let mut next = url.join(&next).map_err(|_| bad_address())?;
                next.query_pairs_mut().append_pair("tz", "0");
                next
            }
        };
        ep.check(&next)?;
        let param = |name| {
            next.query_pairs()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.into_owned())
        };
        if next.path() == "/logout" {
            return Err(match param("ls").as_deref() {
                Some("wd") if codes.used > 0 => ApiError::CodeRejected,
                Some("wd") => ApiError::BadCredentials,
                _ => ApiError::LoginBlocked("mail.com reported a technical error".into()),
            });
        }
        if next.path() == "/"
            && let Some(sid) = param("sid").filter(|s| !s.is_empty())
        {
            return Ok(Session {
                http,
                cookies,
                sid,
                landing: next,
                send_origin: false,
            });
        }
        answer = http.get(next.clone()).send().await?;
        url = next;
    }
    Err(ApiError::LoginBlocked("too many redirects".into()))
}

/// Hands out codes for one login, each of them once.
struct Codes<'a> {
    key: Option<&'a SetupKey>,
    used: usize,
    /// When the code after the last one starts.
    next: u64,
}

impl<'a> Codes<'a> {
    fn new(key: Option<&'a SetupKey>) -> Self {
        Self {
            key,
            used: 0,
            next: 0,
        }
    }

    async fn next(&mut self) -> Result<String> {
        let key = self.key.ok_or(ApiError::CodeNeeded)?;
        if self.used == MAX_CODES {
            return Err(ApiError::CodeRejected);
        }
        let since_1970 = || SystemTime::now().duration_since(UNIX_EPOCH);
        let now = || since_1970().map_err(|_| ApiError::CodeRejected);
        let wait = Duration::from_secs(self.next).saturating_sub(now()?);
        if self.used > 0 {
            debug!("login: the code was not accepted, waiting for the next one");
        }
        tokio::time::sleep(wait).await;
        let (code, next) = key.code(now()?.as_secs());
        self.used += 1;
        self.next = next;
        Ok(code)
    }
}

/// The home page may first redirect to a regional edition.
async fn open_home(ep: &Endpoints, http: &reqwest::Client) -> Result<(Url, String)> {
    let mut url = ep.home.clone();
    for _ in 0..MAX_HOPS {
        ep.check(&url)?;
        let answer = http.get(url.clone()).send().await?;
        match redirect_target(&url, &answer)? {
            Some(next) => url = next,
            None => return Ok((url, success(answer, "opening the home page")?.text().await?)),
        }
    }
    Err(ApiError::LoginBlocked("too many redirects".into()))
}

fn redirect_target(from: &Url, answer: &Response) -> Result<Option<Url>> {
    match answer.status().as_u16() {
        301..=303 => {}
        // These would ask us to send the password again to another address.
        307 | 308 => return Err(ApiError::LoginBlocked("unexpected kind of redirect".into())),
        _ => return Ok(None),
    }
    let target = answer.headers().get(LOCATION).and_then(|v| v.to_str().ok());
    let target = target.ok_or_else(bad_address)?;
    from.join(target).map(Some).map_err(|_| bad_address())
}

fn bad_address() -> ApiError {
    ApiError::Unexpected("invalid address during login".into())
}

fn host(url: &Url) -> &str {
    url.host_str().unwrap_or_default()
}

/// Says where the login stopped, without the query string, which holds secrets.
fn describe(url: &Url, html: &str) -> String {
    debug!("login: the page has {}", page::outline(html));
    // Happens when mail.com does not want this login, whatever the reason. The words
    // on such a page say nothing about the login, so do not guess from them.
    if host(url).starts_with("support.") {
        return "it opened its help pages instead of the mailbox".into();
    }
    let html = html.to_ascii_lowercase();
    let hint = if html.contains("captcha") {
        " (it asks for a captcha)"
    } else if html.contains("two-factor") || html.contains("verification code") {
        " (the page mentions two-factor authentication, but has no form that we know)"
    } else {
        ""
    };
    format!("stopped at {}{}{hint}", host(url), url.path())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_where_the_login_stopped_without_guessing_or_secrets() {
        let help = "<title>Log in at mail.com</title><a>Two-factor authentication</a> captcha";
        let describe = |url: &str, html| describe(&Url::parse(url).unwrap(), html);
        assert_eq!(
            describe("https://support.mail.com/account/login/index.html", help),
            "it opened its help pages instead of the mailbox"
        );
        let text = describe("https://auth.mail.com/step?token=abc", "<p>Two-Factor</p>");
        assert!(text.starts_with("stopped at auth.mail.com/step (the page mentions two-factor"));
        assert!(!text.contains("abc"));
    }
}
