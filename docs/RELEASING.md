# Releases

1. Set the version in `Cargo.toml` and `desktop/Cargo.toml`, and run
   `cargo update --workspace` in both folders.
2. Merge that, then push a tag with the same version, such as `v0.2.0`.

`.github/workflows/release.yml` then runs the tests and publishes a GitHub release
with:

- the desktop app for macOS (Apple silicon), Windows and Linux (x86-64)
- `latest.json`, which installed apps read once a day to find the new version
- the command-line archives with checksums

It also pushes the gateway image to `ghcr.io/j-reed700/buildog-gateway`.

Starting the workflow by hand builds the same files and attaches them to the run,
without publishing anything.

There is no build for Intel Macs, because ONNX Runtime, which the code index uses,
is no longer published for them. On Linux it needs glibc 2.38, so the builds run on
Ubuntu 24.04 and do not start on anything older.

## Set up once

### Update key

Every update is signed, and an installed app refuses one that is not signed with the
key it was built for. The public half is in `desktop/tauri.conf.json`. Store the
private half as a secret:

```sh
gh secret set TAURI_SIGNING_PRIVATE_KEY < ~/.tauri/buildog.key
```

Keep a backup of that file. Without it, installed apps can never be updated again.

### Apple certificate

Without one, macOS refuses to open the app until the user allows it in System
Settings. With an Apple Developer account:

1. In Keychain Access, export your **Developer ID Application** certificate and its
   key as `certificate.p12`, with a password.
2. Create an [app-specific password](https://support.apple.com/102654) for your Apple
   account.
3. Store them. `gh` asks for each value that is not given here.

```sh
base64 -i certificate.p12 | gh secret set APPLE_CERTIFICATE
gh secret set APPLE_CERTIFICATE_PASSWORD
gh secret set APPLE_SIGNING_IDENTITY   # "Developer ID Application: NAME (TEAM ID)"
gh secret set APPLE_ID                 # the account's email address
gh secret set APPLE_PASSWORD           # the app-specific password
gh secret set APPLE_TEAM_ID
```

Delete `certificate.p12` afterwards.

### Windows

The installer is not signed, so Windows asks once before it runs it. Updates
do not ask.
