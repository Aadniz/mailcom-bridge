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
    let hidden = form
        .match_indices("<input")
        .filter_map(|(i, _)| {
            let tag = &form[i..];
            let tag = &tag[..tag.find('>')?];
            if attribute(tag, "type")? != "hidden" {
                return None;
            }
            Some((
                attribute(tag, "name")?,
                attribute(tag, "value").unwrap_or_default(),
            ))
        })
        .collect();
    Some(LoginForm { action, hidden })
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

/// Value of a double-quoted attribute in a single tag.
fn attribute(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    let at = tag
        .match_indices(&needle)
        .map(|(i, _)| i)
        .find(|&i| tag[..i].ends_with(|c: char| c.is_ascii_whitespace()))?;
    let rest = &tag[at + needle.len()..];
    Some(unescape(&rest[..rest.find('"')?]))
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
