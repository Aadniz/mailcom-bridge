//! Client for the API behind mail.com's webmail.
//!
//! Reading uses tokens that cannot change anything. Tokens that can are requested
//! only for the few methods that change the mailbox or send mail. None of them
//! deletes mail: that is always a move to the trash folder.

mod error;
mod login;
mod model;
mod page;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use reqwest::cookie::Jar;
use reqwest::header::{ACCEPT, CONTENT_TYPE, ORIGIN, REFERER, RETRY_AFTER};
use reqwest::{RequestBuilder, Response, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::{debug, info, warn};
use url::Url;

pub use error::{ApiError, SendError};
use login::Session;
pub use model::{Attachment, Folder, Mail, MailPage, Original, Outgoing, OutgoingHeader};

use crate::credentials::Secrets;

type Result<T> = std::result::Result<T, ApiError>;

/// Deliberately generic: says what this is without naming the user or project.
const USER_AGENT: &str = "Mozilla/5.0 (compatible; mail client)";
/// The site whose API this is, for requests that must name it.
const WEBMAIL: &str = "https://webmailer.mail.com";
const MAX_MESSAGE_BYTES: usize = 200 * 1024 * 1024;
/// Never log in more often than this, whatever goes wrong.
const MIN_LOGIN_INTERVAL: Duration = Duration::from_secs(10 * 60);
const TOKEN_MARGIN: Duration = Duration::from_secs(60);
/// How long mail.com may take to accept a mail, upload included. Must be shorter
/// than the time after which mail clients give up (100 seconds in Thunderbird).
const SEND_TIMEOUT: Duration = Duration::from_secs(85);

/// Where to find mail.com. Tests point this at a local fake server.
#[derive(Clone, Debug)]
pub struct Endpoints {
    pub home: Url,
    pub list_config: Url,
    pub detail_config: Url,
    pub compose_config: Url,
    /// Plain-HTTP host allowed in addition to mail.com. Only for tests.
    pub test_host: Option<String>,
    pub min_login_interval: Duration,
}

impl Default for Endpoints {
    fn default() -> Self {
        let url = |s| Url::parse(s).expect("valid built-in URL");
        Self {
            home: url("https://www.mail.com/"),
            list_config: url("https://dl.mail.com/webmailer-mail-list/application-config.js"),
            detail_config: url("https://dl.mail.com/webmailer-mail-detail/application-config.js"),
            compose_config: url("https://dl.mail.com/webmailer-mail-compose/application-config.js"),
            test_host: None,
            min_login_interval: MIN_LOGIN_INTERVAL,
        }
    }
}

impl Endpoints {
    /// Passwords, cookies and tokens only ever go to mail.com over HTTPS, even
    /// if a page or config file names some other address.
    fn check(&self, url: &Url) -> Result<()> {
        let host = url.host_str().unwrap_or_default();
        let official =
            url.scheme() == "https" && (host == "mail.com" || host.ends_with(".mail.com"));
        if official || self.test_host.as_deref() == Some(host) {
            Ok(())
        } else {
            Err(ApiError::ForbiddenHost(host.to_owned()))
        }
    }

    fn parse(&self, url: &str) -> Result<Url> {
        let url = Url::parse(url).map_err(|_| ApiError::Unexpected("invalid URL".into()))?;
        self.check(&url)?;
        Ok(url)
    }

    fn http_client(&self, cookies: Arc<Jar>) -> Result<reqwest::Client> {
        Ok(reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .cookie_provider(cookies)
            .redirect(reqwest::redirect::Policy::none())
            .https_only(self.test_host.is_none())
            .connect_timeout(Duration::from_secs(15))
            // Counts from the start of an upload, so it must not end one too early.
            .read_timeout(SEND_TIMEOUT)
            .build()?)
    }
}

/// What a token allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Scope {
    Read,
    Write,
}

impl Scope {
    fn name(self) -> &'static str {
        match self {
            Self::Read => "mail_mailbox_r",
            Self::Write => "mail_mailbox_w",
        }
    }
}

/// The webmail components whose endpoints we use. Each has its
/// own OAuth client, and we pair them with endpoints the way the website does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Component {
    List,
    Detail,
    Compose,
}

#[derive(Deserialize)]
struct AppConfig {
    authentication: Authentication,
    features: serde_json::Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Authentication {
    client_id: String,
    client_secret: String,
    oauth_endpoint_token: String,
}

struct Config {
    list: AppConfig,
    detail: AppConfig,
    compose: AppConfig,
}

impl Config {
    fn auth(&self, component: Component) -> &Authentication {
        match component {
            Component::List => &self.list.authentication,
            Component::Detail => &self.detail.authentication,
            Component::Compose => &self.compose.authentication,
        }
    }
}

fn endpoint(config: &AppConfig, feature: &str, name: &str) -> Result<String> {
    config.features[feature]["endpoints"][name]["url"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| ApiError::Unexpected(format!("no {name} endpoint in the app config")))
}

enum TokenReply {
    Granted(Token),
    /// `no_session` means that mail.com does not know the session (any more).
    Refused {
        no_session: bool,
        reason: String,
    },
}

/// Media type of mails that we hand over, without its ending.
const OUTGOING: &str = "application/vnd.ui.trinity.minimalmailmessage";

struct Token {
    value: String,
    expires: Instant,
}

#[derive(Default)]
struct State {
    config: Option<Arc<Config>>,
    session: Option<Session>,
    tokens: HashMap<(Component, Scope), Token>,
    last_login: Option<Instant>,
    /// Why logging in again is pointless.
    rejected: Option<ApiError>,
}

pub struct Client {
    endpoints: Endpoints,
    username: String,
    secrets: Secrets,
    state: Mutex<State>,
}

/// A change to several mails at once. Fields left out stay as they are.
#[derive(Default, Serialize)]
struct BatchUpdate {
    #[serde(skip_serializing_if = "Option::is_none")]
    read: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    flagged: Option<bool>,
    #[serde(rename = "folderURI", skip_serializing_if = "Option::is_none")]
    folder_uri: Option<String>,
    #[serde(rename = "folderType", skip_serializing_if = "Option::is_none")]
    folder_type: Option<String>,
    #[serde(rename = "mailURIs")]
    mail_uris: Vec<String>,
}

/// What became of one mail of a [`BatchUpdate`], as an HTTP status.
#[derive(Deserialize)]
struct UpdateResult {
    status: u16,
}

#[derive(Deserialize)]
struct TokenAnswer {
    access_token: String,
    expires_in: u64,
}

impl Client {
    pub fn new(endpoints: Endpoints, username: String, secrets: Secrets) -> Self {
        Self {
            endpoints,
            username,
            secrets,
            state: Mutex::default(),
        }
    }

    /// All real folders, parents before children.
    pub async fn folders(&self) -> Result<Vec<Folder>> {
        let config = self.config().await?;
        let mut url = self
            .endpoints
            .parse(&endpoint(&config.list, "mailBox", "getFolders")?)?;
        url.query_pairs_mut()
            .append_pair("absoluteURI", "false")
            .append_pair("q.folder-nature.eq", "PHYSICAL");
        let answer = self
            .send(Component::List, Scope::Read, "listing folders", |http| {
                http.get(url.clone()).header(
                    ACCEPT,
                    "application/vnd.ui.trinity.folders-v4+json; charset=utf-8",
                )
            })
            .await?;
        Ok(json::<model::RawFolders>(answer, "folder list")
            .await?
            .flatten())
    }

    /// One page of a folder, newest first.
    pub async fn mails(&self, folder_id: &str, offset: usize, amount: usize) -> Result<MailPage> {
        let config = self.config().await?;
        let mut url = self
            .endpoints
            .parse(&endpoint(&config.list, "mailList", "getMails")?)?;
        url.query_pairs_mut()
            .append_pair("folderTypeOrId", folder_id)
            .append_pair("offset", &offset.to_string())
            .append_pair("amount", &amount.to_string())
            .append_pair("orderBy", "INTERNALDATE DESC");
        // This is a POST on the website too, but it only reads.
        let answer = self
            .send(Component::List, Scope::Read, "listing mails", |http| {
                http.post(url.clone())
                    .header(
                        ACCEPT,
                        "application/vnd.1and1.mms.unified-maillist-v1+json; charset=utf-8",
                    )
                    .header(
                        CONTENT_TYPE,
                        "application/vnd.1and1.mms.inboxadrequest-v1+json; charset=utf-8",
                    )
                    .body("")
            })
            .await?;
        json::<model::RawMailPage>(answer, "mail list")
            .await?
            .into_page()
            .map_err(|e| ApiError::Unexpected(format!("mail list: {e}")))
    }

    /// The complete original message, exactly as mail.com stores it.
    pub async fn raw_mail(&self, mail_id: &str) -> Result<Vec<u8>> {
        let config = self.config().await?;
        let template = endpoint(&config.detail, "mailBox", "getRawMail")?;
        let id: String = url::form_urlencoded::byte_serialize(mail_id.as_bytes()).collect();
        // Form encoding writes a space as "+", which means a literal plus in a path.
        let id = id.replace('+', "%20");
        let mut url = self.endpoints.parse(&template.replace("{mailId}", &id))?;
        url.query_pairs_mut().append_pair("absoluteURI", "false");
        let mut answer = self
            .send(
                Component::Detail,
                Scope::Read,
                "downloading a mail",
                |http| http.get(url.clone()).header(ACCEPT, "message/rfc822"),
            )
            .await?;
        let kind = answer
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if kind.starts_with("text/html") || kind.contains("json") {
            return Err(ApiError::Unexpected(format!(
                "got {kind} instead of a mail"
            )));
        }
        let mut body = Vec::new();
        while let Some(chunk) = answer.chunk().await? {
            if body.len() + chunk.len() > MAX_MESSAGE_BYTES {
                return Err(ApiError::Unexpected("mail is too large".into()));
            }
            body.extend_from_slice(&chunk);
        }
        if body.is_empty() {
            return Err(ApiError::Unexpected("got an empty mail".into()));
        }
        Ok(body)
    }

    /// Returns the ids of the mails that mail.com refused to change.
    pub async fn set_flags(
        &self,
        ids: &[String],
        read: Option<bool>,
        flagged: Option<bool>,
    ) -> Result<Vec<String>> {
        let update = BatchUpdate {
            read,
            flagged,
            ..Default::default()
        };
        self.update(ids, update).await
    }

    /// Returns the ids of the mails that mail.com refused to move.
    pub async fn move_mails(
        &self,
        ids: &[String],
        folder_id: &str,
        kind: &str,
    ) -> Result<Vec<String>> {
        // The website names only the type for spam, probably so that the filter learns.
        let folder_uri = (kind != "SPAM").then(|| format!("../Folder/{folder_id}"));
        let update = BatchUpdate {
            folder_uri,
            folder_type: Some(kind.to_owned()),
            ..Default::default()
        };
        self.update(ids, update).await
    }

    /// Doing this twice is harmless, unlike sending a mail.
    async fn update(&self, ids: &[String], mut update: BatchUpdate) -> Result<Vec<String>> {
        update.mail_uris = ids.iter().map(|id| format!("/Mail/{id}")).collect();
        let body = serde_json::to_string(&update).expect("plain data");
        let config = self.config().await?;
        let mut url = self
            .endpoints
            .parse(&endpoint(&config.list, "mailBox", "updateMails")?)?;
        url.query_pairs_mut().append_pair("absoluteURI", "false");
        const TYPE: &str = "application/vnd.ui.trinity.message.batchupdate";
        let answer = self
            .send(Component::List, Scope::Write, "changing mails", |http| {
                http.post(url.clone())
                    .header(CONTENT_TYPE, format!("{TYPE}-v2+json; charset=utf-8"))
                    .header(ACCEPT, format!("{TYPE}.result-v2+json; charset=utf-8"))
                    .body(body.clone())
            })
            .await?;
        // The request as a whole succeeds even if single mails are refused.
        let results: HashMap<String, UpdateResult> = json(answer, "result of a change").await?;
        let refused = |id: &&String| {
            let result = results.get(*id);
            result.is_none_or(|r| !(200..300).contains(&r.status))
        };
        let refused: Vec<String> = ids.iter().filter(refused).cloned().collect();
        if !refused.is_empty() {
            let statuses: Vec<u16> = results.values().map(|r| r.status).collect();
            warn!(
                "mail.com refused to change {} of {} mails, statuses {statuses:?}",
                refused.len(),
                ids.len()
            );
        }
        Ok(refused)
    }

    /// Sends a mail. mail.com keeps the copy in the Sent folder itself.
    pub async fn send_mail(&self, mail: &Outgoing) -> std::result::Result<(), SendError> {
        use SendError::{NotSent, Unclear};
        let config = self.config().await.map_err(NotSent)?;
        let url = endpoint(&config.compose, "mailBox", "mailSubmission");
        let mut url = url
            .and_then(|url| self.endpoints.parse(&url))
            .map_err(NotSent)?;
        url.query_pairs_mut().append_pair("absoluteURI", "false");
        let body = serde_json::to_string(mail).expect("plain data");
        let answer = self
            .request(Component::Compose, Scope::Write, "sending a mail", |http| {
                http.post(url.clone())
                    .timeout(SEND_TIMEOUT)
                    .header(CONTENT_TYPE, format!("{OUTGOING}+json; charset=utf-8"))
                    .header(ACCEPT, "text/plain")
                    .body(body.clone())
            })
            .await
            .map_err(|e| match e {
                Failure::Before(e) => NotSent(e),
                Failure::Meanwhile(e) => Unclear(e),
            })?;
        let status = answer.status();
        if status.is_success() {
            // The mail is on its way, whatever happens to the rest of the answer.
            let answer = answer.text().await.unwrap_or_default();
            debug!("answer to the mail: {}", shape(&answer));
            return Ok(());
        }
        let error = refused(answer).await;
        Err(if status.is_client_error() {
            NotSent(error)
        } else {
            Unclear(error)
        })
    }

    /// Saves a new draft and returns its id.
    pub async fn create_draft(&self, mail: &Outgoing) -> Result<String> {
        let config = self.config().await?;
        let template = endpoint(&config.compose, "mailBox", "createMail")?;
        let mut url = self
            .endpoints
            .parse(&template.replace("{folderIdOrType}", "DRAFTS"))?;
        url.query_pairs_mut()
            .append_pair("absoluteURI", "false")
            .append_pair("mail.attribute.flag", "READ");
        let body = serde_json::to_string(mail).expect("plain data");
        let answer = self
            .request(Component::Compose, Scope::Write, "saving a draft", |http| {
                http.post(url.clone())
                    .timeout(SEND_TIMEOUT)
                    .header(CONTENT_TYPE, format!("{OUTGOING}-v2+json; charset=utf-8"))
                    .header(
                        ACCEPT,
                        "application/vnd.ui.trinity.message+json; client-meta=mail-drop;",
                    )
                    .body(body.clone())
            })
            .await?;
        if !answer.status().is_success() {
            return Err(refused(answer).await);
        }
        let answer: serde_json::Value = json(answer, "saved draft").await?;
        let id = answer["attribute"]["mailIdentifier"].as_str();
        id.map(str::to_owned).ok_or_else(|| {
            debug!("answer to the draft: {}", outline(&answer));
            ApiError::Unexpected("the saved draft has no id".into())
        })
    }

    async fn config(&self) -> Result<Arc<Config>> {
        self.config_in(&mut *self.state.lock().await).await
    }

    async fn config_in(&self, state: &mut State) -> Result<Arc<Config>> {
        if let Some(config) = &state.config {
            return Ok(config.clone());
        }
        let http = self.endpoints.http_client(Arc::default())?;
        let load = async |url: &Url| -> Result<AppConfig> {
            self.endpoints.check(url)?;
            let answer = success(
                http.get(url.clone()).send().await?,
                "loading the app config",
            )?;
            page::js_config(&answer.text().await?)
                .ok_or_else(|| ApiError::Unexpected("unreadable app config".into()))
        };
        let config = Arc::new(Config {
            list: load(&self.endpoints.list_config).await?,
            detail: load(&self.endpoints.detail_config).await?,
            compose: load(&self.endpoints.compose_config).await?,
        });
        state.config = Some(config.clone());
        Ok(config)
    }

    /// Sends an API request and expects it to succeed.
    async fn send(
        &self,
        component: Component,
        scope: Scope,
        what: &'static str,
        build: impl Fn(&reqwest::Client) -> RequestBuilder,
    ) -> Result<Response> {
        success(self.request(component, scope, what, build).await?, what)
    }

    /// Sends an API request, renewing the token once if it is refused. A request
    /// that mail.com may have received is never repeated for any other reason.
    async fn request(
        &self,
        component: Component,
        scope: Scope,
        what: &'static str,
        build: impl Fn(&reqwest::Client) -> RequestBuilder,
    ) -> std::result::Result<Response, Failure> {
        let mut retried = false;
        loop {
            let token = self.token(component, scope).await;
            let (http, token) = token.map_err(Failure::Before)?;
            let answer = build(&http).bearer_auth(&token).send().await;
            let answer = answer.map_err(|e| {
                if e.is_connect() || e.is_builder() {
                    Failure::Before(e.into())
                } else {
                    Failure::Meanwhile(e.into())
                }
            })?;
            if answer.status() != StatusCode::UNAUTHORIZED {
                return Ok(answer);
            }
            let mut state = self.state.lock().await;
            if state
                .tokens
                .get(&(component, scope))
                .is_some_and(|t| t.value == token)
            {
                state.tokens.remove(&(component, scope));
            }
            if retried {
                // A brand-new token was refused as well, so the session is no good.
                state.session = None;
                state.tokens.clear();
                return Err(Failure::Before(ApiError::SessionExpired));
            }
            debug!("{what}: token refused, getting a new one");
            retried = true;
        }
    }

    /// Returns a valid token, logging in if needed. The lock is held throughout,
    /// so parallel requests can never trigger parallel logins.
    async fn token(&self, component: Component, scope: Scope) -> Result<(reqwest::Client, String)> {
        let state = &mut *self.state.lock().await;
        let config = self.config_in(state).await?;
        let auth = config.auth(component);
        for _ in 0..2 {
            let fresh = state.session.is_none();
            if fresh {
                self.log_in(state).await?;
            }
            let session = state.session.as_mut().expect("logged in above");
            if let Some(token) = state.tokens.get(&(component, scope))
                && token.expires > Instant::now()
            {
                return Ok((session.http.clone(), token.value.clone()));
            }
            let answer = if fresh {
                self.first_token(session, auth, scope).await?
            } else {
                self.request_token(session, auth, scope).await?
            };
            match answer {
                TokenReply::Granted(token) => {
                    let result = (session.http.clone(), token.value.clone());
                    state.tokens.insert((component, scope), token);
                    return Ok(result);
                }
                TokenReply::Refused { reason, .. } if fresh => {
                    state.session = None;
                    return Err(ApiError::LoginBlocked(format!("no token: {reason}")));
                }
                TokenReply::Refused {
                    no_session: true, ..
                } => {
                    info!("mail.com session has expired");
                    state.session = None;
                    state.tokens.clear();
                }
                TokenReply::Refused { reason, .. } => {
                    return Err(ApiError::Unexpected(format!("no token: {reason}")));
                }
            }
        }
        Err(ApiError::SessionExpired)
    }

    async fn log_in(&self, state: &mut State) -> Result<()> {
        if let Some(error) = state.rejected.as_ref().and_then(ApiError::final_copy) {
            return Err(error);
        }
        if state
            .last_login
            .is_some_and(|t| t.elapsed() < self.endpoints.min_login_interval)
        {
            return Err(ApiError::LoginThrottled);
        }
        state.last_login = Some(Instant::now());
        info!("logging in to mail.com");
        match login::log_in(&self.endpoints, &self.username, &self.secrets).await {
            Ok(session) => {
                state.session = Some(session);
                Ok(())
            }
            Err(e) => {
                // Repeating a rejected password or code could lock the account.
                state.rejected = e.final_copy();
                Err(e)
            }
        }
    }

    /// Gets the first token of a new session, adding one step of what the website
    /// does at a time. If none of them helps, the reasons for all are reported.
    async fn first_token(
        &self,
        session: &mut Session,
        auth: &Authentication,
        scope: Scope,
    ) -> Result<TokenReply> {
        let mut reasons = Vec::new();
        for step in [
            "directly",
            "after opening the mailbox",
            "as the webmail page",
        ] {
            match step {
                "after opening the mailbox" => {
                    let page = session.http.get(session.landing.clone()).send().await?;
                    debug!("mailbox page: {}", page.status());
                    // Read to the end, as a browser would, in case that matters.
                    page.bytes().await?;
                }
                "as the webmail page" => session.send_origin = true,
                _ => {}
            }
            match self.request_token(session, auth, scope).await? {
                TokenReply::Refused { reason, .. } => reasons.push(format!("{step}: {reason}")),
                granted => {
                    debug!("token granted {step}");
                    return Ok(granted);
                }
            }
        }
        reasons.push(session.cookie_summary(&self.endpoints.parse(&auth.oauth_endpoint_token)?));
        Ok(TokenReply::Refused {
            no_session: false,
            reason: reasons.join("; "),
        })
    }

    async fn request_token(
        &self,
        session: &Session,
        auth: &Authentication,
        scope: Scope,
    ) -> Result<TokenReply> {
        let mut url = self.endpoints.parse(&auth.oauth_endpoint_token)?;
        url.query_pairs_mut().append_pair("sid", &session.sid);
        let mut request = session
            .http
            .post(url)
            .basic_auth(&auth.client_id, Some(&auth.client_secret))
            .form(&[
                ("grant_type", "urn:mam:oauth:grant-type:spa"),
                ("scope", scope.name()),
            ]);
        if session.send_origin {
            request = request
                .header(ORIGIN, WEBMAIL)
                .header(REFERER, format!("{WEBMAIL}/"));
        }
        let answer = request.send().await?;
        let status = answer.status();
        if matches!(status.as_u16(), 400 | 401 | 403) {
            let reason = refusal(&answer.bytes().await?);
            return Ok(TokenReply::Refused {
                no_session: reason.contains("NO_SESSION"),
                reason: format!("{} {reason}", status.as_u16()),
            });
        }
        let answer: TokenAnswer = json(success(answer, "getting a token")?, "token").await?;
        let lifetime = Duration::from_secs(answer.expires_in);
        let lifetime = lifetime.saturating_sub(TOKEN_MARGIN).max(lifetime / 2);
        Ok(TokenReply::Granted(Token {
            value: answer.access_token,
            expires: Instant::now() + lifetime,
        }))
    }
}

/// Why there is no answer to a request.
enum Failure {
    /// mail.com cannot have received it.
    Before(ApiError),
    /// It may have been received and carried out.
    Meanwhile(ApiError),
}

impl From<Failure> for ApiError {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Before(e) | Failure::Meanwhile(e) => e,
        }
    }
}

/// Turns an unsuccessful answer into an error that has mail.com's reason.
async fn refused(answer: Response) -> ApiError {
    if let Some(error) = rate_limited(&answer) {
        return error;
    }
    let status = answer.status().as_u16();
    let reason = refusal(&answer.bytes().await.unwrap_or_default());
    ApiError::Refused { status, reason }
}

fn rate_limited(answer: &Response) -> Option<ApiError> {
    (answer.status() == StatusCode::TOO_MANY_REQUESTS).then(|| {
        let wait = answer.headers().get(RETRY_AFTER);
        let wait = wait.and_then(|v| v.to_str().ok()?.parse().ok());
        ApiError::RateLimited(wait.map(Duration::from_secs))
    })
}

/// An answer with all letters and digits hidden, which still shows its format.
fn shape(text: &str) -> String {
    let mask = |c: char| match c {
        '0'..='9' => '9',
        c if c.is_alphanumeric() => 'x',
        c if c.is_control() => ' ',
        c => c,
    };
    text.chars().take(200).map(mask).collect()
}

/// The structure of an answer without its texts, which may be private.
fn outline(value: &serde_json::Value) -> String {
    use serde_json::Value;
    match value {
        Value::String(_) => "text".into(),
        Value::Array(list) => match list.first() {
            Some(first) => format!("[{} x {}]", list.len(), outline(first)),
            None => "[]".into(),
        },
        Value::Object(fields) => {
            let fields: Vec<String> = fields
                .iter()
                .map(|(name, value)| format!("{name}: {}", outline(value)))
                .collect();
            format!("{{{}}}", fields.join(", "))
        }
        other => other.to_string(),
    }
}

/// The reasons in a refusal, without anything that could be a secret or an address.
fn refusal(body: &[u8]) -> String {
    let Ok(body) = serde_json::from_slice::<serde_json::Value>(body) else {
        return "without a readable reason".into();
    };
    let codes: Vec<String> = ["error", "error_description", "title", "detail"]
        .iter()
        .filter_map(|key| body[key].as_str())
        .map(|text| {
            text.split_whitespace()
                .map(|word| {
                    if word.len() > 48 {
                        "<long value>"
                    } else if word.contains('@') {
                        "<address>"
                    } else {
                        word
                    }
                })
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .filter(|c| !c.is_control())
                .take(160)
                .collect()
        })
        .collect();
    if codes.is_empty() {
        "without a reason".into()
    } else {
        codes.join(" / ")
    }
}

fn success(answer: Response, what: &'static str) -> Result<Response> {
    let status = answer.status();
    if status.is_success() {
        return Ok(answer);
    }
    Err(rate_limited(&answer).unwrap_or(ApiError::Status {
        what,
        status: status.as_u16(),
    }))
}

/// Parses JSON, reporting where it went wrong but never the content.
async fn json<T: serde::de::DeserializeOwned>(answer: Response, what: &str) -> Result<T> {
    let body = answer.bytes().await?;
    serde_json::from_slice(&body).map_err(|e| {
        ApiError::Unexpected(format!(
            "{what}: {:?} error at byte {}",
            e.classify(),
            e.column()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusals_keep_codes_but_not_long_values() {
        let body = format!(
            r#"{{"error":"a_code","error_description":"X.Y for {}"}}"#,
            "k".repeat(96)
        );
        assert_eq!(refusal(body.as_bytes()), "a_code / X.Y for <long value>");
        assert_eq!(refusal(b"<html>"), "without a readable reason");
        assert_eq!(refusal(b"{}"), "without a reason");
    }

    #[test]
    fn only_https_mail_com_is_allowed() {
        let e = Endpoints::default();
        for ok in ["https://mail.com/", "https://login.mail.com/login"] {
            assert!(e.parse(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://login.mail.com/",
            "https://evilmail.com/",
            "https://mail.com.evil.example/",
            "https://mail.com@evil.example/",
            "http://127.0.0.1/",
        ] {
            assert!(e.parse(bad).is_err(), "{bad}");
        }
    }
}
