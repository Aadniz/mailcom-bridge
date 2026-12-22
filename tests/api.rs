mod common;

use std::time::Duration;

use axum::http::StatusCode;
use axum::response::Html;
use common::{Shared, USER, client, mail, start};
use mailcom_bridge::api::{ApiError, Client};
use mailcom_bridge::probe;
use serde_json::json;

/// Logins and tokens so far. Locks once; two locks in one expression would hang.
fn counts(state: &Shared) -> (u32, u32) {
    let s = state.lock().unwrap();
    (s.logins, s.tokens)
}

#[tokio::test]
async fn reads_folders_lists_and_mails() {
    let (state, ep) = start().await;
    let odd = "a/b?c d";
    state.lock().unwrap().mails.insert(
        "f1".into(),
        vec![
            mail("m1", 1000, true),
            mail("m2", 2000, false),
            mail(odd, 500, true),
        ],
    );
    let c = client(ep);
    let folders = c.folders().await.unwrap();
    assert_eq!((folders[0].total, folders[0].unread), (3, 1));
    let page = c.mails("f1", 0, 2).await.unwrap();
    assert_eq!(page.total, 3);
    assert_eq!(
        page.mails.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["m2", "m1"]
    );
    assert_eq!(c.raw_mail("m1").await.unwrap(), mail("m1", 0, true).raw);
    assert_eq!(c.raw_mail(odd).await.unwrap(), mail(odd, 0, true).raw);

    let s = state.lock().unwrap();
    assert_eq!(
        (s.logins, s.tokens),
        (1, 2),
        "one login, one token per component"
    );
    assert!(
        s.scopes.iter().all(|s| s == "mail_mailbox_r"),
        "only the read scope"
    );
}

#[tokio::test]
async fn a_rejected_password_is_never_tried_again() {
    let (state, ep) = start().await;
    let c = Client::new(ep, common::USER.into(), "wrong".into());
    for _ in 0..3 {
        assert!(matches!(c.folders().await, Err(ApiError::BadCredentials)));
    }
    assert_eq!(state.lock().unwrap().logins, 1);
}

#[tokio::test]
async fn parallel_requests_share_one_login() {
    let (state, ep) = start().await;
    let c = client(ep);
    let (a, b, d) = tokio::join!(c.folders(), c.folders(), c.mails("f1", 0, 5));
    assert!(a.is_ok() && b.is_ok() && d.is_ok());
    assert_eq!(state.lock().unwrap().logins, 1);
}

#[tokio::test]
async fn a_refused_token_is_renewed_once() {
    let (state, ep) = start().await;
    let c = client(ep);
    c.folders().await.unwrap();
    state.lock().unwrap().refuse_next_tokens = 1;
    c.folders().await.unwrap();
    assert_eq!(counts(&state), (1, 2));

    state.lock().unwrap().refuse_next_tokens = 2;
    assert!(matches!(c.folders().await, Err(ApiError::SessionExpired)));
    c.folders().await.unwrap();
    assert_eq!(
        state.lock().unwrap().logins,
        2,
        "a broken session leads to a new login"
    );
}

#[tokio::test]
async fn an_expired_session_logs_in_again_but_not_too_often() {
    let (state, mut ep) = start().await;
    let c = client(ep.clone());
    c.folders().await.unwrap();
    let expire = || {
        let mut s = state.lock().unwrap();
        s.session = None;
        s.refuse_next_tokens = 1;
    };
    expire();
    c.folders().await.unwrap();
    assert_eq!(state.lock().unwrap().logins, 2);

    ep.min_login_interval = Duration::from_secs(600);
    let c = client(ep);
    c.folders().await.unwrap();
    expire();
    assert!(matches!(c.folders().await, Err(ApiError::LoginThrottled)));
    assert_eq!(state.lock().unwrap().logins, 3);
}

#[tokio::test]
async fn adds_the_steps_a_new_session_needs() {
    for (landing, origin) in [(true, false), (false, true), (true, true)] {
        for refusal in [None, Some("OAuthBridge.OTHER".to_string())] {
            let (state, ep) = start().await;
            {
                let mut s = state.lock().unwrap();
                (s.needs_landing, s.needs_origin, s.refusal) = (landing, origin, refusal);
            }
            let c = client(ep);
            c.folders().await.unwrap();
            c.raw_mail("x").await.unwrap_err();
            assert_eq!(
                counts(&state),
                (1, 2),
                "later tokens work without a new login"
            );
        }
    }
}

#[tokio::test]
async fn a_refused_token_reports_every_reason_but_no_secrets() {
    let (state, ep) = start().await;
    {
        let mut s = state.lock().unwrap();
        (s.needs_landing, s.never_lands) = (true, true);
        s.refusal = Some("OAuthBridge.OTHER".into());
    }
    let error = client(ep).folders().await.unwrap_err().to_string();
    assert_eq!(
        error
            .matches("400 unauthorized_user / OAuthBridge.OTHER")
            .count(),
        3,
        "{error}"
    );
    assert!(
        error.contains("cookies for 127.0.0.1: sess") && !error.contains("s1"),
        "{error}"
    );
    assert_eq!(counts(&state).0, 1);
}

#[tokio::test]
async fn the_password_is_not_sent_to_other_hosts() {
    let (state, ep) = start().await;
    let base = state.lock().unwrap().base.replace("127.0.0.1", "localhost");
    state.lock().unwrap().form_action = Some(format!("{base}/login"));
    assert!(matches!(
        client(ep).folders().await,
        Err(ApiError::ForbiddenHost(_))
    ));
    assert_eq!(state.lock().unwrap().logins, 0);
}

#[tokio::test]
async fn does_not_resend_the_password_on_a_307() {
    let (state, ep) = start().await;
    state.lock().unwrap().login_redirect = Some(StatusCode::TEMPORARY_REDIRECT);
    assert!(matches!(
        client(ep).folders().await,
        Err(ApiError::LoginBlocked(_))
    ));
    assert_eq!(state.lock().unwrap().logins, 1);
}

#[tokio::test]
async fn reports_a_captcha() {
    let (state, ep) = start().await;
    state.lock().unwrap().after_login = Some(Html("<div class='CaptchaBox'>".into()));
    let error = client(ep).folders().await.unwrap_err().to_string();
    assert!(
        error.contains("captcha") && error.contains("/login"),
        "{error}"
    );
}

#[tokio::test]
async fn download_errors_are_told_apart() {
    let (state, ep) = start().await;
    state.lock().unwrap().fail_next_raw =
        vec![StatusCode::TOO_MANY_REQUESTS, StatusCode::BAD_GATEWAY];
    let c = client(ep);
    let wait = Some(Duration::from_secs(7));
    assert!(matches!(c.raw_mail("x").await, Err(ApiError::RateLimited(w)) if w == wait));
    assert!(matches!(
        c.raw_mail("x").await,
        Err(ApiError::Status { status: 502, .. })
    ));
    assert!(matches!(
        c.raw_mail("x").await,
        Err(ApiError::Status { status: 404, .. })
    ));
    state.lock().unwrap().raw_as_html = true;
    assert!(matches!(
        c.raw_mail("x").await,
        Err(ApiError::Unexpected(_))
    ));
}

#[tokio::test]
async fn the_users_own_tests_pass_and_leave_no_trace() {
    let (state, endpoints) = start().await;
    {
        let mut s = state.lock().unwrap();
        for (id, name, kind) in [
            ("d", "Drafts", "DRAFTS"),
            ("t", "Trash", "TRASH"),
            ("b", "Some test", "USER_DEFINED"),
        ] {
            s.folders.push((id.into(), name.into(), kind.into()));
        }
        s.mails.insert("f1".into(), vec![mail("a", 1, true)]);
        s.mails
            .insert("b".into(), vec![mail("t1", 1, false), mail("t2", 2, true)]);
    }
    let client = client(endpoints);
    let pause = Duration::from_millis(10);
    probe::changing(&client, pause).await.unwrap();
    {
        let s = state.lock().unwrap();
        let mails = &s.mails["b"];
        assert_eq!(mails.len(), 2);
        let newest = mails.iter().find(|m| m.id == "t2").unwrap();
        assert!(newest.read && !newest.flagged);
        assert!(
            s.updates
                .iter()
                .all(|u| u["mailURIs"] == json!(["/Mail/t2"]))
        );
    }
    let to = "friend@example.org";
    probe::sending(&client, USER, to, pause).await.unwrap();
    let s = state.lock().unwrap();
    assert_eq!((s.sent.len(), s.drafts.len()), (1, 1));
    assert_eq!(s.sent[0]["mailHeader"]["to"], json!([to]));
    assert_eq!((s.mails["d"].len(), s.mails["t"].len()), (0, 1));
}
