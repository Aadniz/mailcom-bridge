**_This breaks mail.com ToS, use at own risk_**

# Mailcom bridge

As of December 17th, mail.com stopped supporting IMAP for free accounts.
This is a bit frustrating for people who never knew they were going to make this feature paid 10 years ago.

So here is a way around.

---

Similar to [Hydroxide](https://github.com/emersion/hydroxide) (protonmail bridge), this is a bridge for mail.com.

## Setting up

### Clone/build

```bash
$ git clone git@github.com:Aadniz/mailcom-bridge.git
$ cd mailcom-bridge
$ cargo build --release
```

Then the executable is available at `target/release/mailcom-bridge`

### Generate the bridge password

Run this command to generate the bridge password (it will ask for your real password):

```bash
$ ./mailcom-bridge auth your@mail.com
```

Write down the key it generates, and use that as the password in your mail client (Thunderbird/Outlook/etc).

### Start the bridge

Start the bridge with this command:

```bash
$ ./mailcom-bridge serve
```

When started, it should be listening on port 1144 (IMAP) and 1026 (SMTP) by default.

If you want it to always run the bridge in the background as a systemd service, you can copy the [`contrib/mailcom-bridge.service`](contrib/mailcom-bridge.service) file to `~/.config/systemd/user/mailcom-bridge.service`, edit the `ExecStart=` to point to the path of `mailcom-bridge`, then run these commands to start/enable it:

```bash
$ systemctl --user daemon-reload
$ systemctl --user enable --now mailcom-bridge.service
```

### Add account to mail client

Now that the key is generated, add your mail.com account to your mail client.

Enter the mail address as the username, and the generated password as the password. Set security to "None".

Set IMAP: 127.0.0.1:1144, and SMTP: 127.0.0.1:1026
