//! Logs in through mail.com's normal login form.

use std::sync::Arc;

use reqwest::Response;
use reqwest::cookie::{CookieStore, Jar};
use reqwest::header::LOCATION;
use tracing::debug;
use url::Url;

use super::{ApiError, Endpoints, Result, page, success};

const MAX_HOPS: usize = 12;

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

pub(super) async fn log_in(ep: &Endpoints, username: &str, password: &str) -> Result<Session> {
    let cookies = Arc::new(Jar::default());
    let http = ep.http_client(cookies.clone())?;
    let (home, html) = open_home(ep, &http).await?;
    let form = page::login_form(&html)
        .ok_or_else(|| ApiError::LoginBlocked("no login form on the home page".into()))?;
    let action = home.join(&form.action).map_err(|_| bad_address())?;
    ep.check(&action)?;

    let mut fields = form.hidden;
    fields.push(("username".into(), username.into()));
    fields.push(("password".into(), password.into()));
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
    let html = html.to_ascii_lowercase();
    let hint = if html.contains("captcha") {
        " (it asks for a captcha)"
    } else if html.contains("two-factor") || html.contains("verification code") {
        " (it asks for a second factor)"
    } else {
        ""
    };
    format!("stopped at {}{}{hint}", host(url), url.path())
}
