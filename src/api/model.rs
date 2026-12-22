//! The parts of mail.com's JSON that the bridge uses, and the types it turns them into.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq)]
pub struct Folder {
    pub id: String,
    /// Names from the top-level folder down to this one.
    pub path: Vec<String>,
    /// mail.com's own type, such as INBOX, SENT or USER_DEFINED.
    pub kind: String,
    pub total: u64,
    pub unread: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Mail {
    pub id: String,
    /// Milliseconds since the Unix epoch.
    pub internal_date: i64,
    pub size: u64,
    pub read: bool,
    pub flagged: bool,
    pub replied: bool,
    pub forwarded: bool,
    pub subject: String,
}

#[derive(Debug, PartialEq)]
pub struct MailPage {
    pub mails: Vec<Mail>,
    pub total: u64,
}

/// A mail to be sent or saved as a draft, in the form that the website uses.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Outgoing {
    pub mail_header: OutgoingHeader,
    /// Either this or the plain text, never both.
    pub html_body: Option<String>,
    pub plaintext_body: Option<String>,
    pub mail_client_meta: ClientMeta,
    #[serde(rename = "transientMailProperties")]
    pub original: Original,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutgoingHeader {
    pub message_type: &'static str,
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    /// "1" is high and "5" is low.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disposition_notification_to: Option<Vec<String>>,
}

/// Always empty here: data about large files shared through mail.com's cloud.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ClientMeta {
    #[serde(rename = "mail-drop")]
    mail_drop: Option<String>,
}

/// mail.com's id of the mail that is being answered or forwarded.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Original {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forward: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    pub base64data: String,
    pub filename: String,
    pub content_type: String,
    pub inline: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RawFolders {
    folders: Vec<RawFolder>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFolder {
    folder_identifier: String,
    #[serde(default)]
    quota: RawQuota,
    attribute: RawFolderAttribute,
    #[serde(default)]
    folders: Vec<RawFolder>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct RawQuota {
    total_messages: u64,
    unread_messages: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFolderAttribute {
    folder_name: String,
    folder_type: String,
    #[serde(default, rename = "virtual")]
    is_virtual: bool,
}

impl RawFolders {
    pub(super) fn flatten(self) -> Vec<Folder> {
        fn walk(folders: Vec<RawFolder>, parent: &[String], out: &mut Vec<Folder>) {
            for f in folders {
                let mut path = parent.to_vec();
                path.push(f.attribute.folder_name);
                if !f.attribute.is_virtual {
                    out.push(Folder {
                        id: f.folder_identifier,
                        path: path.clone(),
                        kind: f.attribute.folder_type,
                        total: f.quota.total_messages,
                        unread: f.quota.unread_messages,
                    });
                }
                walk(f.folders, &path, out);
            }
        }
        let mut out = Vec::new();
        walk(self.folders, &[], &mut out);
        out
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RawMailPage {
    #[serde(default)]
    mail_list_elements: Vec<RawElement>,
    total_count: u64,
}

/// List entries can also be adverts, so anything that is not a mail is skipped.
#[derive(Deserialize)]
struct RawElement {
    #[serde(rename = "rawData")]
    raw_data: Option<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMail {
    attribute: RawMailAttribute,
    #[serde(default)]
    mail_header: RawMailHeader,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMailAttribute {
    mail_identifier: String,
    internal_date: i64,
    #[serde(default)]
    size: u64,
    read: bool,
    #[serde(default)]
    flagged: bool,
    #[serde(default)]
    replied: bool,
    #[serde(default)]
    forwarded: bool,
}

#[derive(Deserialize, Default)]
struct RawMailHeader {
    subject: Option<String>,
}

impl RawMailPage {
    pub(super) fn into_page(self) -> Result<MailPage, serde_json::Error> {
        let mut mails = Vec::with_capacity(self.mail_list_elements.len());
        for data in self
            .mail_list_elements
            .into_iter()
            .filter_map(|e| e.raw_data)
        {
            if data.pointer("/attribute/mailIdentifier").is_none() {
                continue;
            }
            let m: RawMail = serde_json::from_value(data)?;
            mails.push(Mail {
                id: m.attribute.mail_identifier,
                internal_date: m.attribute.internal_date,
                size: m.attribute.size,
                read: m.attribute.read,
                flagged: m.attribute.flagged,
                replied: m.attribute.replied,
                forwarded: m.attribute.forwarded,
                subject: m.mail_header.subject.unwrap_or_default(),
            });
        }
        Ok(MailPage {
            mails,
            total: self.total_count,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn flattens_nested_folders_and_skips_virtual_ones() {
        let raw: RawFolders = serde_json::from_value(json!({"folders": [
            {"folderIdentifier": "1", "quota": {"totalMessages": 7, "unreadMessages": 2},
             "attribute": {"folderName": "Work", "folderType": "USER_DEFINED", "virtual": false},
             "folders": [{"folderIdentifier": "2", "attribute":
                {"folderName": "Old", "folderType": "USER_DEFINED"}, "folders": []}]},
            {"folderIdentifier": "3", "attribute":
                {"folderName": "Unread", "folderType": "UNREAD", "virtual": true}}
        ]}))
        .unwrap();
        let folders = raw.flatten();
        assert_eq!(folders.len(), 2);
        assert_eq!((folders[0].total, folders[0].unread), (7, 2));
        assert_eq!(folders[1].path, ["Work", "Old"]);
    }

    #[test]
    fn skips_adverts_but_not_malformed_mails() {
        let mail = json!({"rawData": {"attribute": {"mailIdentifier": "m1", "internalDate": 5,
            "read": true, "size": 10}, "mailHeader": {"subject": "Hi"}}, "type": "MAIL"});
        let page = |v| {
            serde_json::from_value::<RawMailPage>(v)
                .unwrap()
                .into_page()
        };
        let ok = page(json!({"mailListElements": [mail, {"type": "AD"},
            {"rawData": {"banner": 1}, "type": "AD"}], "totalCount": 1}))
        .unwrap();
        assert_eq!((ok.mails.len(), ok.total), (1, 1));
        assert_eq!(ok.mails[0].subject, "Hi");
        assert!(
            page(json!({"mailListElements": [{"rawData":
            {"attribute": {"mailIdentifier": "m1"}}}], "totalCount": 1}))
            .is_err()
        );
    }
}
