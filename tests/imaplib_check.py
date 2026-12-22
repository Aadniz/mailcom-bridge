"""Checks a running bridge with Python's own IMAP client. Never changes anything.

Usage: MAILCOM_BRIDGE_PASS=... python3 tests/imaplib_check.py ADDRESS [PORT]
Prints counts and results only, no mail contents.
"""

import email
import imaplib
import os
import sys

user = sys.argv[1]
port = int(sys.argv[2]) if len(sys.argv) > 2 else 1144
failed = False


def check(name, ok, note=""):
    global failed
    failed |= not ok
    print("ok  " if ok else "FAIL", name, note)


imap = imaplib.IMAP4("127.0.0.1", port, timeout=60)
imap.login(user, os.environ["MAILCOM_BRIDGE_PASS"])
status, folders = imap.list()
check("list", status == "OK" and any(b'"INBOX"' in f for f in folders), f"{len(folders)} folders")
# Opened as read-only, so that nothing below could change real mail.
status, data = imap.select("INBOX", readonly=True)
total = int(data[0])
check("select", status == "OK", f"{total} mails")

status, data = imap.uid("SEARCH", None, "ALL")
uids = data[0].split()
check("search", len(uids) == total and uids == sorted(uids, key=int))
unseen = imap.uid("SEARCH", None, "UNSEEN")[1][0].split()

for uid in uids[:3] + uids[-3:]:
    status, data = imap.uid("FETCH", uid, "(RFC822.SIZE BODY.PEEK[] BODYSTRUCTURE ENVELOPE)")
    raw = next(d[1] for d in data if isinstance(d, tuple) and b"BODY[]" in d[0])
    size = int(data[0][0].split(b"RFC822.SIZE ")[1].split()[0])
    message = email.message_from_bytes(raw)
    check(f"fetch {uid.decode()}", size == len(raw) and len(message.keys()) > 0, f"{size} bytes")
    if message.is_multipart():
        first = message.get_payload(0)
        status, data = imap.uid("FETCH", uid, "(BODY.PEEK[1] BODY.PEEK[1.MIME])")
        got = next(d[1] for d in data if isinstance(d, tuple) and b"BODY[1]" in d[0])
        same = first.is_multipart() or got.split() == first.get_payload().encode(
            "utf-8", "surrogateescape").split()
        check("  part 1 matches Python's parser", same)

if uids:
    check("COPY refused", imap.uid("COPY", uids[0], "INBOX")[0] == "NO")
check("APPEND refused", imap.append("INBOX", None, None, b"Subject: x\r\n\r\nx")[0] == "NO")
check("CREATE refused", imap.create("bridge-check")[0] == "NO")
check("nothing became read", imap.uid("SEARCH", None, "UNSEEN")[1][0].split() == unseen)
imap.logout()
sys.exit(failed)
