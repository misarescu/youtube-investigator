//! Operator-selected storage. A caller supplies only an object key, never a URI.

use std::env;
use std::net::IpAddr;
use std::path::PathBuf;

use url::{Host, Url};

use super::{Secret, Settings, bool_value, u64_value};
use crate::error::{Error, Result};

/// Additional settings for the supervised Rust worker, never its subprocesses.
pub const STORAGE_ENV: &[&str] = &[
    "IMPORT_ROOT_ACCESS_KEY_ID",
    "IMPORT_ROOT_SECRET_ACCESS_KEY",
    "IMPORT_ROOT_S3_ENDPOINT",
    "IMPORT_ROOT_S3_REGION",
    "IMPORT_ROOT_S3_PATH_STYLE",
    "IMPORT_ROOT_USERNAME",
    "IMPORT_ROOT_PASSWORD",
    "IMPORT_ROOT_ALLOW_HTTP",
    "MEDIA_ROOT_ACCESS_KEY_ID",
    "MEDIA_ROOT_SECRET_ACCESS_KEY",
    "MEDIA_ROOT_S3_ENDPOINT",
    "MEDIA_ROOT_S3_REGION",
    "MEDIA_ROOT_S3_PATH_STYLE",
    "MEDIA_ROOT_USERNAME",
    "MEDIA_ROOT_PASSWORD",
    "MEDIA_ROOT_ALLOW_HTTP",
    "TRANSFER_TIMEOUT",
];

#[derive(Clone)]
pub struct RemoteRoot {
    /// HTTP(S) origin without a trailing slash.
    pub endpoint: String,
    /// Decoded key prefix, empty or without leading and trailing slashes.
    pub prefix: String,
    /// Absent for WebDAV.
    pub bucket: Option<String>,
    pub region: String,
    pub path_style: bool,
    /// S3 access key ID or WebDAV username.
    pub username: Secret,
    /// S3 secret access key or WebDAV password.
    pub password: Secret,
}

impl std::fmt::Debug for RemoteRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RemoteRoot(***)")
    }
}

/// A key is literal data. The backend must escape each segment, including any
/// percent sign, when building the request. Never pass a key to URL resolution.
pub fn validate_remote_key(key: &str) -> Result<()> {
    if key.len() > 1024
        || key.contains('\\')
        || key.chars().any(char::is_control)
        || key.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(Error::validation("Invalid relative storage key"));
    }
    Ok(())
}

// An unreadable custom endpoint must never select the AWS default instead.
pub(super) fn from_env(name: &str) -> Result<Option<String>> {
    match env::var(name) {
        Ok(value) => Ok((!value.is_empty()).then_some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(_) => Err(Error::validation(format!("Invalid {name}"))),
    }
}

impl Settings {
    pub fn has_import_root(&self) -> bool {
        self.import_root.is_some() || self.remote_import.is_some()
    }

    pub fn has_media_root(&self) -> bool {
        self.media_root.is_some() || self.remote_media.is_some()
    }

    pub(super) fn read_storage(
        &mut self,
        get: impl Fn(&str) -> Result<Option<String>>,
    ) -> Result<()> {
        (self.import_root, self.remote_import) = root("IMPORT_ROOT", &get)?;
        (self.media_root, self.remote_media) = root("MEDIA_ROOT", &get)?;
        if let (Some(a), Some(b)) = (&self.remote_import, &self.remote_media)
            && a.endpoint == b.endpoint
            && a.bucket == b.bucket
            && (within(&a.prefix, &b.prefix) || within(&b.prefix, &a.prefix))
        {
            return Err(Error::validation(
                "IMPORT_ROOT and MEDIA_ROOT must be separate",
            ));
        }
        let archive = get("AUDIO_ARCHIVE_ROOT")?;
        if archive.as_deref().is_some_and(has_scheme) {
            return Err(Error::validation("AUDIO_ARCHIVE_ROOT must be a local path"));
        }
        self.audio_archive_root = archive.map(PathBuf::from);
        self.transfer_timeout = u64_value(
            "TRANSFER_TIMEOUT",
            get("TRANSFER_TIMEOUT")?,
            self.transfer_timeout,
            60,
            86_400,
        )?;
        Ok(())
    }
}

fn within(prefix: &str, parent: &str) -> bool {
    parent.is_empty()
        || prefix == parent
        || prefix
            .strip_prefix(parent)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn has_scheme(value: &str) -> bool {
    let Some((scheme, rest)) = value.trim_start().split_once(':') else {
        return false;
    };
    // Preserve drive paths on Windows, including forward-slash spelling.
    if scheme.len() == 1 && rest.starts_with(['/', '\\']) && !rest.starts_with("//") {
        return false;
    }
    // Even malformed schemes with an authority must not leak into path output.
    if rest.starts_with("//") && !scheme.contains(['/', '\\']) {
        return true;
    }
    scheme
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b))
}

fn root(
    name: &str,
    get: &impl Fn(&str) -> Result<Option<String>>,
) -> Result<(Option<PathBuf>, Option<RemoteRoot>)> {
    let Some(raw) = get(name)? else {
        return Ok((None, None));
    };
    if !has_scheme(&raw) {
        return Ok((Some(PathBuf::from(raw)), None));
    }

    let invalid = || Error::validation(format!("Invalid storage URI for {name}"));
    let (scheme, rest) = raw.split_once("://").ok_or_else(invalid)?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.is_empty()
        || authority.contains('@')
        || rest.contains(['?', '#', '\\'])
        || rest.chars().any(char::is_control)
    {
        return Err(invalid());
    }
    let prefix = decode_prefix(path).ok_or_else(invalid)?;
    let setting = |suffix: &str| get(&format!("{name}_{suffix}"));
    let credential = |suffix: &str| {
        setting(suffix)?
            .filter(|s| !s.chars().any(char::is_control))
            .map(Secret::new)
            .ok_or_else(|| Error::validation(format!("Missing or invalid {name}_{suffix}")))
    };
    let allow_http = setting("ALLOW_HTTP")?.as_deref() == Some("1");
    let remote = match scheme.to_ascii_lowercase().as_str() {
        "s3" => {
            if !valid_bucket(authority) {
                return Err(invalid());
            }
            let region = setting("S3_REGION")?.unwrap_or_else(|| "us-east-1".into());
            if !region
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err(Error::validation(format!("Invalid {name}_S3_REGION")));
            }
            let custom = setting("S3_ENDPOINT")?;
            let style = bool_value(
                &format!("{name}_S3_PATH_STYLE"),
                setting("S3_PATH_STYLE")?,
                custom.is_some(),
            )?;
            let endpoint = match custom {
                Some(raw) => origin(&format!("{name}_S3_ENDPOINT"), &raw, allow_http)?,
                None => format!("https://s3.{region}.amazonaws.com"),
            };
            RemoteRoot {
                endpoint,
                prefix,
                bucket: Some(authority.into()),
                region,
                path_style: style,
                username: credential("ACCESS_KEY_ID")?,
                password: credential("SECRET_ACCESS_KEY")?,
            }
        }
        dav @ ("webdav+https" | "webdav+http") => {
            let protocol = dav.trim_start_matches("webdav+");
            let endpoint = origin(name, &format!("{protocol}://{authority}"), allow_http)?;
            let username = credential("USERNAME")?;
            if username.expose().contains(':') {
                return Err(Error::validation(format!("Invalid {name}_USERNAME")));
            }
            RemoteRoot {
                endpoint,
                prefix,
                bucket: None,
                region: String::new(),
                path_style: false,
                username,
                password: credential("PASSWORD")?,
            }
        }
        _ => return Err(invalid()),
    };
    Ok((None, Some(remote)))
}

fn valid_bucket(bucket: &str) -> bool {
    bucket.len() <= 63
        && bucket.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// Check the raw authority first. URL parsing alone would discard empty user
/// information, control characters, and paths like /secret/.. before validation.
fn origin(name: &str, raw: &str, allow_http: bool) -> Result<String> {
    let invalid = || Error::validation(format!("Invalid storage endpoint for {name}"));
    let (_, rest) = raw.split_once("://").ok_or_else(invalid)?;
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty()
        || authority.ends_with(':')
        || authority.contains(['@', '/', '\\', '?', '#', '%'])
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(invalid());
    }
    let url = Url::parse(raw).map_err(|_| invalid())?;
    let host = url.host().ok_or_else(invalid)?;
    if url.port() == Some(0) {
        return Err(invalid());
    }
    match url.scheme() {
        "https" => {}
        "http" if allow_http && private_network(host) => {}
        _ => return Err(invalid()),
    }
    Ok(url.origin().ascii_serialization())
}

fn private_network(host: Host<&str>) -> bool {
    let ip = match host {
        // The operator vouches for private DNS when setting ALLOW_HTTP.
        Host::Domain(_) => return true,
        Host::Ipv4(ip) => IpAddr::V4(ip),
        Host::Ipv6(ip) => IpAddr::V6(ip).to_canonical(),
    };
    match ip {
        IpAddr::V4(ip) => {
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || matches!(ip.octets(), [100, 64..=127, _, _])
        }
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

// Decode operator URI segments once, before a URL parser can fold dot segments.
// A slash in a percent escape cannot introduce another path component.
fn decode_prefix(path: &str) -> Option<String> {
    if path.is_empty() {
        return Some(String::new());
    }
    let path = path.strip_suffix('/').unwrap_or(path);
    let mut decoded = Vec::with_capacity(path.len());
    let mut bytes = path.as_bytes().iter().copied();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let mut value = [0];
            hex::decode_to_slice([bytes.next()?, bytes.next()?], &mut value).ok()?;
            if value[0] == b'/' {
                return None;
            }
            decoded.push(value[0]);
        } else {
            decoded.push(b);
        }
    }
    let prefix = String::from_utf8(decoded).ok()?;
    validate_remote_key(&prefix).ok()?;
    Some(prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Do not change the process environment while other tests are running.
    fn settings(vars: &[(&str, &str)]) -> Result<Settings> {
        let mut settings = Settings::default();
        settings.read_storage(|name| {
            assert!(
                matches!(name, "IMPORT_ROOT" | "MEDIA_ROOT" | "AUDIO_ARCHIVE_ROOT")
                    || STORAGE_ENV.contains(&name),
                "worker would not receive {name}"
            );
            Ok(vars
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string()))
        })?;
        Ok(settings)
    }

    #[test]
    fn local_paths_stay_local_and_the_archive_never_accepts_a_uri() {
        let empty = settings(&[]).unwrap();
        assert!(!empty.has_import_root() && !empty.has_media_root());
        for path in [
            "./local",
            "/tmp/in:box",
            r"C:\inputs",
            "C:/media",
            "//nas/share",
        ] {
            let s = settings(&[("IMPORT_ROOT", path), ("MEDIA_ROOT", "output")]).unwrap();
            assert!(s.has_import_root() && s.has_media_root());
            assert!(s.remote_import.is_none() && s.remote_media.is_none());
            assert_eq!(s.import_root.unwrap(), PathBuf::from(path));
        }
        let error = settings(&[("AUDIO_ARCHIVE_ROOT", "s3://private")]).unwrap_err();
        assert_eq!(error.to_string(), "AUDIO_ARCHIVE_ROOT must be a local path");
    }

    #[test]
    fn independent_roots_keep_credentials_and_addresses_out_of_debug() {
        let s = settings(&[
            ("IMPORT_ROOT", "s3://hidden-bucket/in%20box/a+b/"),
            ("IMPORT_ROOT_ACCESS_KEY_ID", "hidden-id"),
            ("IMPORT_ROOT_SECRET_ACCESS_KEY", "hidden-key"),
            ("IMPORT_ROOT_S3_REGION", "eu-west-1"),
            (
                "MEDIA_ROOT",
                "webdav+https://hidden-server:5006/hidden/%C8%99%25/",
            ),
            ("MEDIA_ROOT_USERNAME", "hidden-name"),
            ("MEDIA_ROOT_PASSWORD", "hidden-password"),
        ])
        .unwrap();
        assert!(s.has_import_root() && s.has_media_root());
        assert!(s.import_root.is_none() && s.media_root.is_none());
        assert!(!format!("{s:?}").contains("hidden"));
        let aws = s.remote_import.unwrap();
        assert_eq!(aws.endpoint, "https://s3.eu-west-1.amazonaws.com");
        assert!(!aws.path_style);
        assert_eq!(aws.bucket.as_deref(), Some("hidden-bucket"));
        assert_eq!(aws.prefix, "in box/a+b");
        assert_eq!(aws.username.expose(), "hidden-id");
        assert_eq!(aws.password.expose(), "hidden-key");
        let dav = s.remote_media.unwrap();
        assert_eq!(dav.endpoint, "https://hidden-server:5006");
        assert!(dav.bucket.is_none());
        assert_eq!(dav.prefix, "hidden/ș%");
        assert_eq!(dav.username.expose(), "hidden-name");
        assert_eq!(dav.password.expose(), "hidden-password");
    }

    #[test]
    fn custom_endpoints_default_to_path_style_and_require_their_own_http_opt_in() {
        let mut vars = vec![
            ("MEDIA_ROOT", "s3://media"),
            ("MEDIA_ROOT_S3_ENDPOINT", "http://100.64.1.2:9000/"),
            ("MEDIA_ROOT_ACCESS_KEY_ID", "id"),
            ("MEDIA_ROOT_SECRET_ACCESS_KEY", "key"),
            ("IMPORT_ROOT_ALLOW_HTTP", "1"),
        ];
        assert!(settings(&vars).is_err());
        vars.push(("MEDIA_ROOT_ALLOW_HTTP", "1"));
        let remote = settings(&vars).unwrap().remote_media.unwrap();
        assert_eq!(remote.endpoint, "http://100.64.1.2:9000");
        assert_eq!(remote.region, "us-east-1");
        assert!(remote.prefix.is_empty() && remote.path_style);
        vars.push(("MEDIA_ROOT_S3_PATH_STYLE", "false"));
        assert!(!settings(&vars).unwrap().remote_media.unwrap().path_style);
        for endpoint in [
            "http://8.8.8.8",
            "http://[::ffff:8.8.8.8]",
            "https://hidden@host",
            "https://@host",
            "https://host/hidden/..",
            "https://host?hidden",
            "https://host#hidden",
            "https://host:0",
            "ftp://hidden",
        ] {
            vars[1].1 = endpoint;
            let error = settings(&vars).unwrap_err();
            assert_eq!(
                error.to_string(),
                "Invalid storage endpoint for MEDIA_ROOT_S3_ENDPOINT"
            );
        }
        for allow in ["true", "0", "1"] {
            let dav = settings(&[
                ("IMPORT_ROOT", "webdav+http://[::1]:8000/in"),
                ("IMPORT_ROOT_USERNAME", "name"),
                ("IMPORT_ROOT_PASSWORD", "pass"),
                ("IMPORT_ROOT_ALLOW_HTTP", allow),
            ]);
            assert_eq!(dav.is_ok(), allow == "1");
        }
    }

    #[test]
    fn invalid_uris_and_missing_credentials_never_fall_back_to_local_paths() {
        for uri in [
            "file:///hidden",
            "bad_scheme://hidden",
            "s3:hidden",
            "s3://hidden:123",
            "s3://hidden@bucket",
            "s3://bucket/hidden?",
            "s3://bucket/hidden#",
            "s3://bucket/hidden//",
            "s3://bucket//hidden",
            "s3://bucket/hidden/%ff",
            "s3://bucket/hidden/%",
            "s3://bucket/hidden/%2F",
            "s3://bucket/hidden/%5c",
            "webdav+https://user:hidden@host",
            "webdav+https://@hidden",
            "webdav+https://hidden/%2e.",
            "webdav+https://hidden/share/../other",
            "webdav+https://hidden/%00",
            "webdav+https:///hidden",
            "webdav+https://hidden?x",
        ] {
            let error = settings(&[("IMPORT_ROOT", uri)]).unwrap_err();
            assert_eq!(
                error.to_string(),
                "Invalid storage URI for IMPORT_ROOT",
                "{uri}"
            );
        }
        let error = settings(&[
            ("MEDIA_ROOT", "s3://hidden"),
            ("IMPORT_ROOT_ACCESS_KEY_ID", "unrelated"),
            ("IMPORT_ROOT_SECRET_ACCESS_KEY", "unrelated"),
        ])
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Missing or invalid MEDIA_ROOT_ACCESS_KEY_ID"
        );
    }

    #[test]
    fn separate_remote_prefixes_are_compared_at_segment_boundaries() {
        for (prefix, ok) in [
            ("", false),
            ("/in", false),
            ("/%69n/sub", false),
            ("/inbox", true),
        ] {
            let media = format!("s3://bucket{prefix}");
            assert_eq!(
                settings(&[
                    ("IMPORT_ROOT", "s3://bucket/in/"),
                    ("IMPORT_ROOT_ACCESS_KEY_ID", "first"),
                    ("IMPORT_ROOT_SECRET_ACCESS_KEY", "first"),
                    ("MEDIA_ROOT", &media),
                    ("MEDIA_ROOT_ACCESS_KEY_ID", "second"),
                    ("MEDIA_ROOT_SECRET_ACCESS_KEY", "second"),
                ])
                .is_ok(),
                ok
            );
        }
    }

    #[test]
    fn keys_are_literal_relative_segments_bounded_in_bytes() {
        for key in [
            "",
            "/",
            "/x",
            "x/",
            "x//y",
            ".",
            "..",
            "a/../b",
            "./x",
            "a/.",
            "a\\b",
            "a\0",
            "a\u{85}",
            "a\nb",
            "https://other/path",
        ] {
            assert!(validate_remote_key(key).is_err(), "{key:?}");
        }
        for key in [
            " . /…",
            "a+b/ș #?%20%2F.bin",
            "a:12.txt",
            "%2e%2e/literal",
            ".yi-probe/x",
        ] {
            validate_remote_key(key).unwrap();
        }
        validate_remote_key(&"ș".repeat(512)).unwrap();
        assert!(validate_remote_key(&"ș".repeat(513)).is_err());
    }

    #[test]
    fn transfer_deadline_has_its_own_bounds() {
        assert_eq!(settings(&[]).unwrap().transfer_timeout, 3600);
        for timeout in ["59", "86401", "oops"] {
            assert!(settings(&[("TRANSFER_TIMEOUT", timeout)]).is_err());
        }
        for timeout in [60, 86_400] {
            let s = settings(&[("TRANSFER_TIMEOUT", &timeout.to_string())]).unwrap();
            assert_eq!(s.transfer_timeout, timeout);
            assert_eq!(s.job_timeout, Settings::default().job_timeout);
        }
    }
}
