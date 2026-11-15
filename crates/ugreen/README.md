# lightcraft-ugreen

Unofficial UGOS Pro / UGREENlink client, written in pure Rust, used first by
`ugreen-probe` to validate a NAS before the app enables it as a destination.

Protocol facts are from the MIT-licensed [`TsFreddie/ug-file`](https://github.com/TsFreddie/ug-file)
SDK and observations. This is not affiliated with UGREEN; endpoints can change.

## Probe

Run it from an interactive terminal; missing values are prompted for, and the password/OTP are
typed hidden (never in shell history). Scripts can supply them through the environment instead.
Credentials are never printed:

```text
LIGHTCRAFT_UGREEN_ALIAS=myalias        # or LIGHTCRAFT_UGREEN_URL=https://nas:9443
LIGHTCRAFT_UGREEN_USER=probe
LIGHTCRAFT_UGREEN_PASS=...
LIGHTCRAFT_UGREEN_PATH=/PhotoBackup
LIGHTCRAFT_UGREEN_ROOT_TYPE=3          # 3 shared, 4 personal
cargo run -p lightcraft-ugreen --bin ugreen-probe
```

If OTP is enabled, the probe prompts for the code after the password (or reads
`LIGHTCRAFT_UGREEN_OTP` in a script). The non-interactive equivalent is:

1. resolves the UGREENlink alias (or uses the direct URL),
2. gets the RSA key, encrypts the password and logs in,
3. checks the keepalive session,
4. lists the chosen folder,
5. uploads a small test file, downloads it, compares SHA-256,
6. moves the test file to the NAS recycle bin.

The final JSON line is sanitized and safe to share. It contains no password,
token, session id or RSA key.

## Security

- The password exists only in memory during login. Persist the keepalive
  `Session` only in Android Keystore-backed storage.
- The app must never write credentials or session tokens to `album.json`,
  `destinations.json`, logs or crash reports.
- Direct `https://` URLs with a private/self-signed certificate are rejected by
  the Rustls webpki roots; use UGREENlink or a certificate the public roots
  trust. There is no insecure-verification switch.
- `trash` is used by the probe. `delete` is not implemented in this client.

## Status

Login, OTP, session check, listing, upload, download and trash are implemented
and covered by a local mock-server test. A live NAS run is still required before
the app may enable the UGREENlink destination.
