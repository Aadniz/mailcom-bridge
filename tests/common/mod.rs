//! A small stand-in for mail.com, covering the login and the parts of the API we use.
#![allow(dead_code)]

pub mod bridge;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use mailcom_bridge::api::{Client, Endpoints};
use mailcom_bridge::two_factor::SetupKey;
use serde_json::{Value, json};
use url::Url;

pub const USER: &str = "someone@example.com";
pub const PASSWORD: &str = "p&ss=wörd";
/// Codes change quickly, so that tests need not wait long for the next one.
pub const CODE_PERIOD: u64 = 2;

pub fn setup_key(secret: &str) -> String {
    format!("otpauth://totp/x?secret={secret}&period={CODE_PERIOD}")
}

#[derive(Default, Clone)]
pub struct FakeMail {
    pub id: String,
    pub date: i64,
    pub read: bool,
    pub flagged: bool,
    pub raw: Vec<u8>,
    /// Shown in lists instead of the usual one.
    pub subject: Option<String>,
}

#[derive(Default)]
pub struct Behaviour {
    pub base: String,
    pub form_action: Option<String>,
    pub after_login: Option<Html<String>>,
    pub login_redirect: Option<StatusCode>,
    /// Ask for a code made with this key after the password.
    pub two_factor: Option<String>,
    /// Where a wrong code leads, instead of back to the question.
    pub wrong_code: Option<String>,
    pub code_action: Option<String>,
    pub needs_landing: bool,
    pub needs_origin: bool,
    pub never_lands: bool,
    /// Error code used when a session is not ready for tokens yet.
    pub refusal: Option<String>,
    pub refuse_next_tokens: u32,
    pub fail_next_raw: Vec<StatusCode>,
    pub fail_next_updates: Vec<StatusCode>,
    /// Ids of mails that cannot be changed, although the request succeeds.
    pub unchangeable: HashSet<String>,
    pub raw_as_html: bool,
    /// What happens to the next mails: refused with a status, or after sending it
    /// (`None`) the connection breaks before the answer.
    pub fail_next_sends: Vec<Option<StatusCode>>,
    /// How long it takes until a sent mail shows up in the Sent folder.
    pub sent_delay: Duration,
    /// Answer API requests this slowly, like a real server.
    pub delay: Duration,
    /// How long a mail list is on its way, getting out of date meanwhile.
    pub list_delay: Duration,
    // What the server has seen so far.
    pub logins: u32,
    /// All two-factor codes received.
    pub codes: Vec<String>,
    pub tokens: u32,
    pub raw_downloads: Vec<String>,
    pub folder_requests: u32,
    pub list_requests: u32,
    pub scopes: Vec<String>,
    /// Bodies of all requests for changes.
    pub updates: Vec<Value>,
    pub write_tokens: HashSet<u32>,
    /// Bodies of all mails sent and all drafts saved.
    pub sent: Vec<Value>,
    pub drafts: Vec<Value>,
    pub landed: bool,
    pub session: Option<String>,
    // Mailbox contents.
    pub folders: Vec<(String, String, String)>,
    pub mails: HashMap<String, Vec<FakeMail>>,
}

pub type Shared = Arc<Mutex<Behaviour>>;

pub async fn start() -> (Shared, Endpoints) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let state: Shared = Arc::new(Mutex::new(Behaviour {
        base: base.clone(),
        folders: vec![
            ("f1".into(), "Inbox".into(), "INBOX".into()),
            ("f2".into(), "Sent".into(), "SENT".into()),
        ],
        ..Default::default()
    }));
    let app = Router::new()
        .route("/", get(home))
        .route("/login", post(login).get(interim))
        .route("/code", get(ask_for_code))
        .route("/login/totp", post(code))
        .route("/halogin", get(halogin))
        .route("/logout", get(|| async { "logged out" }))
        .route("/list.js", get(config))
        .route("/detail.js", get(config))
        .route("/compose.js", get(config))
        .route("/token", post(token))
        .route("/folders", get(folders))
        .route("/list", post(list))
        .route("/raw/{id}", get(raw))
        .route("/update", post(update))
        .route("/submit", post(submit))
        .route("/create/{folder}", post(create))
        .layer(DefaultBodyLimit::disable())
        .with_state(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let url = |p: &str| Url::parse(&format!("{base}{p}")).unwrap();
    let endpoints = Endpoints {
        home: url("/"),
        list_config: url("/list.js"),
        detail_config: url("/detail.js"),
        compose_config: url("/compose.js"),
        test_host: Some("127.0.0.1".into()),
        min_login_interval: Duration::ZERO,
    };
    (state, endpoints)
}

pub fn client(endpoints: Endpoints) -> Client {
    Client::new(endpoints, USER.into(), PASSWORD.into())
}

pub fn mail(id: &str, date: i64, read: bool) -> FakeMail {
    let raw = format!(
        "From: Ann <ann@example.org>\r\nTo: {USER}\r\nSubject: Mail {id}\r\n\
         Message-ID: <{id}@example.org>\r\nDate: Tue, 22 Dec 2026 10:00:00 +0000\r\n\r\nBody of {id}\r\n"
    );
    FakeMail {
        id: id.into(),
        date,
        read,
        raw: raw.into_bytes(),
        ..Default::default()
    }
}

fn see_other(to: &str) -> Response {
    (StatusCode::SEE_OTHER, [(header::LOCATION, to.to_owned())]).into_response()
}

fn cookie_ok(headers: &HeaderMap, state: &Behaviour) -> bool {
    let sent = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    state
        .session
        .as_ref()
        .is_some_and(|s| sent.contains(&format!("sess={s}")))
}

async fn home(
    State(state): State<Shared>,
    Query(query): Query<HashMap<String, String>>,
) -> Html<String> {
    let mut s = state.lock().unwrap();
    if query.contains_key("sid") {
        s.landed = !s.never_lands;
        return Html("mailbox".into());
    }
    let action = s.form_action.clone().unwrap_or(format!("{}/login", s.base));
    Html(format!(
        r#"<form data-mod-name="loginform" action="{action}" method="post">
        <input type="hidden" name="service" value="mailint"><input type="hidden" name="x" value="a&amp;b">
        <input type="text" name="username"/><input type="password" name="password"/></form>"#
    ))
}

async fn login(State(state): State<Shared>, Form(form): Form<HashMap<String, String>>) -> Response {
    let mut s = state.lock().unwrap();
    s.logins += 1;
    assert_eq!(
        (form["service"].as_str(), form["x"].as_str()),
        ("mailint", "a&b")
    );
    if form["username"] != USER || form["password"] != PASSWORD {
        return see_other("/logout?ls=wd");
    }
    if let Some(status) = s.login_redirect {
        return (status, [(header::LOCATION, "/elsewhere")]).into_response();
    }
    if let Some(page) = s.after_login.clone() {
        return page.into_response();
    }
    if s.two_factor.is_some() {
        return see_other("/code?secret=1");
    }
    see_other("/login?ott=once")
}

async fn ask_for_code(State(state): State<Shared>) -> Html<String> {
    let action = state.lock().unwrap().code_action.clone();
    let action = action.unwrap_or("/login/totp".into());
    Html(format!(
        r#"<h1>Two-factor authentication</h1><form action="/search"><input name="q"></form>
        <form action="{action}" method="post"><input type="hidden" name="csrf" value="c&amp;d">
        <input type="text" name="totp" maxlength="6"><button name="next" value="1">Next</button></form>"#
    ))
}

/// Accepts each code once, during its own period and the one after it.
async fn code(
    State(state): State<Shared>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let mut s = state.lock().unwrap();
    assert_eq!((form["csrf"].as_str(), form["next"].as_str()), ("c&d", "1"));
    assert_eq!(headers[header::ORIGIN], s.base.as_str());
    assert_eq!(headers[header::REFERER], format!("{}/", s.base).as_str());
    let key = SetupKey::parse(s.two_factor.as_ref().unwrap()).unwrap();
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
    let code = form["totp"].clone();
    let right = [now, now - CODE_PERIOD].map(|time| key.code(time).0);
    let accepted = right.contains(&code) && !s.codes.contains(&code);
    s.codes.push(code);
    match &s.wrong_code {
        _ if accepted => see_other("/login?ott=once"),
        Some(elsewhere) => see_other(elsewhere),
        None => see_other("/code"),
    }
}

async fn interim(Query(query): Query<HashMap<String, String>>) -> Html<String> {
    assert_eq!(query["ott"], "once");
    Html(
        r#"<script>new FeatureDetection({"redirectUrl":"\/halogin?ott=once&lang=en"})</script>"#
            .into(),
    )
}

async fn halogin(
    State(state): State<Shared>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    assert!(query.contains_key("tz"));
    let mut s = state.lock().unwrap();
    let sid = format!("s{}", s.logins);
    s.session = Some(sid.clone());
    s.landed = false;
    let cookie = format!("sess={sid}; HttpOnly; Path=/");
    (
        StatusCode::FOUND,
        [
            (header::LOCATION, format!("/?sid={sid}")),
            (header::SET_COOKIE, cookie),
        ],
    )
        .into_response()
}

async fn config(State(state): State<Shared>) -> String {
    let b = state.lock().unwrap().base.clone();
    let ep = |name: &str, path: &str| json!({ name: {"url": format!("{b}{path}")} });
    let mut mailbox = ep("getFolders", "/folders");
    mailbox["updateMails"] = json!({"url": format!("{b}/update")});
    mailbox["mailSubmission"] = json!({"url": format!("{b}/submit")});
    mailbox["createMail"] = json!({"url": format!("{b}/create/{{folderIdOrType}}")});
    mailbox["getRawMail"] = json!({"url": format!("{b}/raw/{{mailId}}")});
    let config = json!({
        "authentication": {"clientId": "web", "clientSecret": "public",
            "oauthEndpointToken": format!("{b}/token")},
        "features": {"mailBox": {"endpoints": mailbox},
            "mailList": {"endpoints": ep("getMails", "/list")}}
    });
    format!("export const config = {config}\n")
}

async fn token(
    State(state): State<Shared>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let mut s = state.lock().unwrap();
    s.scopes.push(form["scope"].clone());
    let known = s.session.is_some() && query.get("sid") == s.session.as_ref();
    let not_ready =
        (s.needs_landing && !s.landed) || (s.needs_origin && !headers.contains_key(header::ORIGIN));
    if !known || !cookie_ok(&headers, &s) || not_ready {
        let code = s
            .refusal
            .as_deref()
            .filter(|_| not_ready)
            .unwrap_or("OAuthBridge.NO_SESSION");
        let body = json!({"error": "unauthorized_user", "error_description": code});
        return (StatusCode::BAD_REQUEST, body.to_string()).into_response();
    }
    s.tokens += 1;
    if form["scope"] == "mail_mailbox_w" {
        let number = s.tokens;
        s.write_tokens.insert(number);
    }
    json!({"access_token": format!("t{}", s.tokens), "scope": form["scope"],
        "token_type": "Bearer", "expires_in": 3600})
    .to_string()
    .into_response()
}

/// Accepts any token issued so far, unless told to refuse some.
fn authorized(headers: &HeaderMap, s: &mut Behaviour) -> bool {
    authorized_token(headers, s).is_some()
}

fn authorized_token(headers: &HeaderMap, s: &mut Behaviour) -> Option<u32> {
    if s.refuse_next_tokens > 0 {
        s.refuse_next_tokens -= 1;
        return None;
    }
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| {
            v.to_str()
                .ok()?
                .strip_prefix("Bearer t")?
                .parse::<u32>()
                .ok()
        })
        .filter(|n| *n <= s.tokens)
}

/// Builds a message from what the website's editor sends, with a new Message-ID.
fn build(mail: &Value, id: &str) -> FakeMail {
    let header = &mail["mailHeader"];
    assert_eq!(header["messageType"], "MAIL");
    let list = |name: &str| {
        let list = header[name].as_array().unwrap().iter();
        list.map(|a| a.as_str().unwrap())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let encoded = |text: &str| format!("=?UTF-8?B?{}?=", STANDARD.encode(text));
    let subject = header["subject"].as_str().unwrap();
    let mut raw = format!(
        "From: {}\r\nTo: {}\r\nCc: {}\r\nSubject: {}\r\nMessage-ID: <{id}@mail.example>\r\n\
         Date: Tue, 22 Dec 2026 10:00:00 +0000\r\nMIME-Version: 1.0\r\n",
        header["from"].as_str().unwrap(),
        list("to"),
        list("cc"),
        encoded(subject),
    );
    let (kind, body) = match (mail["htmlBody"].as_str(), mail["plaintextBody"].as_str()) {
        (Some(html), None) => ("html", html),
        (None, Some(text)) => ("plain", text),
        both => panic!("expected exactly one body, got {both:?}"),
    };
    let wrapped = |data: &str| {
        let lines = data
            .as_bytes()
            .chunks(76)
            .map(|l| std::str::from_utf8(l).unwrap());
        lines.collect::<Vec<_>>().join("\r\n")
    };
    raw += "Content-Type: multipart/mixed; boundary=b\r\n\r\n";
    raw += &format!(
        "--b\r\nContent-Type: text/{kind}; charset=UTF-8\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n{}\r\n",
        wrapped(&STANDARD.encode(body))
    );
    for file in mail["attachments"].as_array().into_iter().flatten() {
        let data = file["base64data"].as_str().unwrap();
        assert!(STANDARD.decode(data).is_ok());
        let place = if file["inline"] == true {
            "inline"
        } else {
            "attachment"
        };
        raw += &format!(
            "--b\r\nContent-Type: {}\r\nContent-Transfer-Encoding: base64\r\n\
             Content-Disposition: {place}; filename=\"{}\"\r\n",
            file["contentType"].as_str().unwrap(),
            encoded(file["filename"].as_str().unwrap()),
        );
        if let Some(id) = file["contentId"].as_str() {
            raw += &format!("Content-ID: <{id}>\r\n");
        }
        raw += &format!("\r\n{}\r\n", wrapped(data));
    }
    raw += "--b--\r\n";
    let now = std::time::UNIX_EPOCH.elapsed().unwrap();
    FakeMail {
        id: id.into(),
        date: now.as_millis() as i64,
        read: true,
        subject: Some(subject.into()),
        raw: raw.into_bytes(),
        ..Default::default()
    }
}

/// Sends a mail and keeps a copy, like the website's editor.
async fn submit(State(state): State<Shared>, headers: HeaderMap, body: String) -> Response {
    let (answer, delay, copy) = {
        let mut s = state.lock().unwrap();
        let Some(token) = authorized_token(&headers, &mut s) else {
            return StatusCode::UNAUTHORIZED.into_response();
        };
        assert!(s.write_tokens.contains(&token), "sent with a read token");
        assert_eq!(
            headers[header::CONTENT_TYPE],
            "application/vnd.ui.trinity.minimalmailmessage+json; charset=utf-8"
        );
        let failure = (!s.fail_next_sends.is_empty()).then(|| s.fail_next_sends.remove(0));
        if let Some(Some(status)) = failure {
            let reason = json!({"title": "Not today", "detail": "bad ann@example.org"});
            return (status, reason.to_string()).into_response();
        }
        let mail: Value = serde_json::from_str(&body).unwrap();
        s.sent.push(mail.clone());
        let id = format!("sent{}", s.sent.len());
        for original in ["reply", "forward"] {
            let original = mail["transientMailProperties"][original].as_str();
            let known = |id| s.mails.values().flatten().any(|m| m.id == id);
            assert!(original.is_none_or(known), "unknown original");
        }
        let answer = match failure {
            Some(None) => None,
            _ => Some(format!("../Mail/{id}")),
        };
        (answer, s.sent_delay, build(&mail, &id))
    };
    let later = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        let mut s = later.lock().unwrap();
        s.mails.entry("f2".into()).or_default().push(copy);
    });
    match answer {
        Some(answer) => answer.into_response(),
        // Ends the connection without an answer.
        None => std::panic::resume_unwind(Box::new("connection lost")),
    }
}

/// Saves a draft, like the website's editor.
async fn create(
    State(state): State<Shared>,
    Path(folder): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let mut s = state.lock().unwrap();
    let Some(token) = authorized_token(&headers, &mut s) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    assert!(s.write_tokens.contains(&token), "saved with a read token");
    assert_eq!(
        (folder.as_str(), query["mail.attribute.flag"].as_str()),
        ("DRAFTS", "READ")
    );
    assert_eq!(
        headers[header::CONTENT_TYPE],
        "application/vnd.ui.trinity.minimalmailmessage-v2+json; charset=utf-8"
    );
    let mail: Value = serde_json::from_str(&body).unwrap();
    s.drafts.push(mail.clone());
    let id = format!("draft{}", s.drafts.len());
    let draft = build(&mail, &id);
    let drafts = s.folders.iter().find(|(_, _, kind)| kind == "DRAFTS");
    let drafts = drafts.expect("a drafts folder").0.clone();
    s.mails.entry(drafts).or_default().push(draft);
    json!({"attribute": {"mailIdentifier": id}, "mailHeader": mail["mailHeader"]})
        .to_string()
        .into_response()
}

/// Changes flags or moves mails, like the website's batch request.
async fn update(State(state): State<Shared>, headers: HeaderMap, body: String) -> Response {
    let delay = state.lock().unwrap().delay;
    tokio::time::sleep(delay).await;
    let mut s = state.lock().unwrap();
    let Some(token) = authorized_token(&headers, &mut s) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    assert!(s.write_tokens.contains(&token), "changed with a read token");
    assert_eq!(
        headers[header::CONTENT_TYPE],
        "application/vnd.ui.trinity.message.batchupdate-v2+json; charset=utf-8"
    );
    if !s.fail_next_updates.is_empty() {
        return s.fail_next_updates.remove(0).into_response();
    }
    let change: Value = serde_json::from_str(&body).unwrap();
    s.updates.push(change.clone());
    let target = change["folderURI"]
        .as_str()
        .map(|uri| uri.strip_prefix("../Folder/").unwrap().to_owned())
        .or_else(|| {
            let kind = change["folderType"].as_str()?;
            let folder = s.folders.iter().find(|(_, _, k)| k == kind).unwrap();
            Some(folder.0.clone())
        });
    let mut results = serde_json::Map::new();
    for uri in change["mailURIs"].as_array().unwrap() {
        let id = uri.as_str().unwrap().strip_prefix("/Mail/").unwrap();
        let refused = s.unchangeable.contains(id);
        let status = if refused { 409 } else { 204 };
        results.insert(id.into(), json!({"detail": "some text", "status": status}));
        if refused {
            continue;
        }
        for mail in s.mails.values_mut().flatten().filter(|m| m.id == id) {
            mail.read = change["read"].as_bool().unwrap_or(mail.read);
            mail.flagged = change["flagged"].as_bool().unwrap_or(mail.flagged);
        }
        if let Some(target) = &target {
            let mut moved = Vec::new();
            for mails in s.mails.values_mut() {
                moved.extend(mails.extract_if(.., |m| m.id == id));
            }
            s.mails.entry(target.clone()).or_default().extend(moved);
        }
    }
    Value::Object(results).to_string().into_response()
}

async fn folders(State(state): State<Shared>, headers: HeaderMap) -> Response {
    let delay = state.lock().unwrap().delay;
    tokio::time::sleep(delay).await;
    let mut s = state.lock().unwrap();
    if !authorized(&headers, &mut s) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    s.folder_requests += 1;
    let list: Vec<Value> = s
        .folders
        .iter()
        .map(|(id, name, kind)| {
            let mails = s.mails.get(id).map(Vec::as_slice).unwrap_or_default();
            json!({"folderIdentifier": id,
                "quota": {"totalMessages": mails.len(),
                    "unreadMessages": mails.iter().filter(|m| !m.read).count()},
                "attribute": {"folderName": name, "folderType": kind, "virtual": false},
                "folders": []})
        })
        .collect();
    json!({ "folders": list }).to_string().into_response()
}

async fn list(
    State(state): State<Shared>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let (answer, delay) = {
        let mut s = state.lock().unwrap();
        if !authorized(&headers, &mut s) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        s.list_requests += 1;
        (mail_list(&s, &query), s.list_delay)
    };
    tokio::time::sleep(delay).await;
    answer.into_response()
}

fn mail_list(s: &Behaviour, query: &HashMap<String, String>) -> String {
    assert_eq!(query["orderBy"], "INTERNALDATE DESC");
    let (offset, amount): (usize, usize) = (
        query["offset"].parse().unwrap(),
        query["amount"].parse().unwrap(),
    );
    let mut mails = s
        .mails
        .get(&query["folderTypeOrId"])
        .cloned()
        .unwrap_or_default();
    mails.sort_by_key(|m| std::cmp::Reverse(m.date));
    let page: Vec<Value> = mails
        .iter()
        .skip(offset)
        .take(amount)
        .map(|m| {
            json!({"type": "MAIL", "rawData": {
                "attribute": {"mailIdentifier": m.id, "internalDate": m.date, "size": m.raw.len(),
                    "read": m.read, "flagged": m.flagged, "replied": false, "forwarded": false},
                "mailHeader": {"subject": m.subject.clone().unwrap_or(format!("Mail {}", m.id))}}})
        })
        .collect();
    json!({"mailListElements": page, "totalCount": mails.len()}).to_string()
}

async fn raw(State(state): State<Shared>, Path(id): Path<String>, headers: HeaderMap) -> Response {
    let delay = state.lock().unwrap().delay;
    tokio::time::sleep(delay).await;
    let mut s = state.lock().unwrap();
    if !authorized(&headers, &mut s) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !s.fail_next_raw.is_empty() {
        let status = s.fail_next_raw.remove(0);
        return (status, [(header::RETRY_AFTER, "7")]).into_response();
    }
    if s.raw_as_html {
        return Html("<h1>Please log in</h1>").into_response();
    }
    let found = s
        .mails
        .values()
        .flatten()
        .find(|m| m.id == id)
        .map(|m| m.raw.clone());
    match found {
        Some(raw) => {
            s.raw_downloads.push(id);
            ([(header::CONTENT_TYPE, "message/rfc822")], Bytes::from(raw)).into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
