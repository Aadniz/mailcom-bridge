//! Small parsers for the few HTML and JavaScript pages involved in logging in.

use serde::de::DeserializeOwned;

/// The login form: where to post it, and its hidden fields.
#[derive(Debug, PartialEq)]
pub struct LoginForm {
    pub action: String,
    pub hidden: Vec<(String, String)>,
}

pub fn login_form(html: &str) -> Option<LoginForm> {
    let marker = html.find("data-mod-name=\"loginform\"")?;
    let start = html[..marker].rfind("<form")?;
    let form = &html[start..];
    let form = &form[..form.find("</form>")?];
    let action = attribute(&form[..form.find('>')?], "action")?;
    let hidden = hidden_fields(form);
    Some(LoginForm { action, hidden })
}

/// The form that asks for a code from an authenticator app.
#[derive(Debug, PartialEq)]
pub struct CodeForm {
    pub action: String,
    /// Everything to send besides the code.
    pub fields: Vec<(String, String)>,
    pub code_field: String,
}

pub fn code_form(html: &str) -> Option<CodeForm> {
    forms(html).find_map(|form| {
        let action = attribute(tags(form, "<form").next()?, "action").unwrap_or_default();
        let visible: Vec<_> = tags(form, "<input")
            .filter(|tag| {
                let kind = attribute(tag, "type").unwrap_or_default();
                matches!(kind.as_str(), "" | "text" | "tel" | "number" | "password")
            })
            .filter_map(|tag| attribute(tag, "name"))
            .collect();
        let path = action.split(['?', '#']).next().unwrap_or_default();
        let code_field = match visible.iter().find(|name| *name == "totp") {
            Some(name) => name.clone(),
            None if path.ends_with("/totp") && visible.len() == 1 => visible[0].clone(),
            None => return None,
        };
        let mut fields = hidden_fields(form);
        // Browsers also send the name of the button that was clicked.
        fields.extend(
            tags(form, "<button")
                .chain(tags(form, "<input"))
                .filter(|tag| match attribute(tag, "type") {
                    Some(kind) => kind == "submit",
                    None => tag.starts_with("<button"),
                })
                .find_map(name_and_value),
        );
        Some(CodeForm {
            action,
            fields,
            code_field,
        })
    })
}

/// Which forms a page has, with the names of their fields but no values.
pub fn outline(html: &str) -> String {
    let forms: Vec<_> = forms(html)
        .map(|form| {
            let action = tags(form, "<form")
                .next()
                .and_then(|tag| attribute(tag, "action"))
                .unwrap_or_default();
            let fields: Vec<_> = tags(form, "<input")
                .chain(tags(form, "<button"))
                .filter_map(|tag| attribute(tag, "name"))
                .collect();
            let path = action.split(['?', '#']).next().unwrap_or_default();
            format!("form to {path:?} with {}", fields.join(", "))
        })
        .collect();
    if forms.is_empty() {
        "no forms".into()
    } else {
        forms.join("; ")
    }
}

fn forms(html: &str) -> impl Iterator<Item = &str> {
    html.match_indices("<form").map(|(i, _)| {
        let form = &html[i..];
        &form[..form.find("</form>").unwrap_or(form.len())]
    })
}

/// All tags that start with `opening`, without the closing bracket.
fn tags<'a>(form: &'a str, opening: &str) -> impl Iterator<Item = &'a str> {
    form.match_indices(opening).filter_map(|(i, _)| {
        let tag = &form[i..];
        Some(&tag[..tag.find('>')?])
    })
}

fn hidden_fields(form: &str) -> Vec<(String, String)> {
    tags(form, "<input")
        .filter(|tag| attribute(tag, "type").as_deref() == Some("hidden"))
        .filter_map(name_and_value)
        .collect()
}

fn name_and_value(tag: &str) -> Option<(String, String)> {
    Some((
        attribute(tag, "name")?,
        attribute(tag, "value").unwrap_or_default(),
    ))
}

/// The address the "please wait" page continues to. It is plain JSON in the page.
pub fn redirect_url(html: &str) -> Option<String> {
    let key = "\"redirectUrl\":";
    let at = html.find(key)? + key.len();
    first_json(&html[at..])
}

/// Reads `export const config = {...}` from an application-config.js file.
pub fn js_config<T: DeserializeOwned>(js: &str) -> Option<T> {
    first_json(&js[js.find('{')?..])
}

fn first_json<T: DeserializeOwned>(text: &str) -> Option<T> {
    serde_json::Deserializer::from_str(text)
        .into_iter()
        .next()?
        .ok()
}

/// Value of an attribute in a single tag.
fn attribute(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=");
    let at = tag
        .match_indices(&needle)
        .map(|(i, _)| i)
        .find(|&i| tag[..i].ends_with(|c: char| c.is_ascii_whitespace()))?;
    let rest = &tag[at + needle.len()..];
    let value = match rest.chars().next()? {
        quote @ ('"' | '\'') => {
            let rest = &rest[1..];
            &rest[..rest.find(quote)?]
        }
        _ => rest.split_ascii_whitespace().next()?,
    };
    Some(unescape(value))
}

fn unescape(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = r#"<form action="/search"><input type="hidden" name="no" value="1"></form>
        <form data-mod-name="loginform" aria-labelledby="x" action="https://login.mail.com/login" method="post">
          <input type="hidden" name="ibaInfo" id="iba">
          <input type="hidden" name="successURL" value="https://$(clientName)-$(dataCenter).mail.com/login">
          <input type="hidden" name="q" value="a&amp;b&quot;c">
          <input type="text" name="username"/><input type="password" name="password"/>
        </form>"#;

    #[test]
    fn finds_the_login_form_and_only_its_hidden_fields() {
        let form = login_form(HOME).unwrap();
        assert_eq!(form.action, "https://login.mail.com/login");
        let expected = [
            ("ibaInfo", ""),
            (
                "successURL",
                "https://$(clientName)-$(dataCenter).mail.com/login",
            ),
            ("q", "a&b\"c"),
        ];
        let expected: Vec<_> = expected
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect();
        assert_eq!(form.hidden, expected);
        assert_eq!(login_form("<form action=\"/x\"></form>"), None);
    }

    #[test]
    fn finds_the_code_form() {
        let html = r#"<form action="/search"><input name="q"></form>
            <form method='post' action="https://login.mail.com/login/totp?x=1">
            <input type=hidden name=csrf value='a&amp;b'><input name="totp" maxlength="6">
            <input type="checkbox" name="trust" value="1">
            <button type="button" name="help">?</button><button name="submit" value="next">Next</button></form>"#;
        let form = code_form(html).unwrap();
        assert_eq!(form.action, "https://login.mail.com/login/totp?x=1");
        assert_eq!(form.code_field, "totp");
        let expected = [("csrf", "a&b"), ("submit", "next")];
        assert_eq!(
            form.fields,
            expected.map(|(a, b)| (a.to_string(), b.to_string()))
        );
        assert_eq!(
            outline(html),
            "form to \"/search\" with q; form to \"https://login.mail.com/login/totp\" with \
             csrf, totp, trust, help, submit"
        );

        let other_name = r#"<form action="/login/totp"><input type="tel" name="code"></form>"#;
        assert_eq!(code_form(other_name).unwrap().code_field, "code");
    }

    #[test]
    fn takes_no_other_form_for_the_code_form() {
        assert_eq!(code_form(HOME), None);
        let help =
            r#"<h1>Two-factor authentication (TOTP)</h1><form action="/s"><input name="q"></form>"#;
        assert_eq!(code_form(help), None);
        assert_eq!(code_form("<form"), None);
        assert_eq!(outline("<p>totp</p>"), "no forms");
    }

    #[test]
    fn finds_the_continue_address() {
        let html = r#"var fd = new FeatureDetection({"brand":"mailcom","redirectUrl":"\/halogin?edition=US\u0026lang=en","targetUrl":null});"#;
        assert_eq!(
            redirect_url(html).as_deref(),
            Some("/halogin?edition=US&lang=en")
        );
        assert_eq!(redirect_url("nothing here"), None);
    }

    #[test]
    fn reads_js_config() {
        let v: serde_json::Value =
            js_config("export const config = {\"a\":{\"b\":1}}\n// trailing").unwrap();
        assert_eq!(v["a"]["b"], 1);
    }
}
