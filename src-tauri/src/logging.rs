//! Rolling log appender and credential redaction.
//! Logs to `%APPDATA%\com.streamy.desktop\logs\` with passwords/auth tokens stripped.

use std::io::Write;
use std::path::PathBuf;
use tracing_appender::non_blocking::NonBlocking;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, EnvFilter};

/// Redact credentials, auth headers, and passwords from log strings.
pub fn redact_credentials(msg: &str) -> String {
    // Redact Basic auth
    let mut out = msg.to_string();
    let mut search_from = 0;
    while let Some(rel) = out[search_from..].find("Basic ") {
        let start = search_from + rel + 6;
        let rest = &out[start..];
        let end = rest
            .find(|c: char| c.is_whitespace() || c == '"' || c == '\'')
            .unwrap_or(rest.len());
        if end > 0 && !rest.starts_with("[REDACTED]") {
            out.replace_range(start..start + end, "[REDACTED]");
        }
        search_from = start;
    }

    // Redact password="..." or password: "..."
    let patterns = [
        "password=",
        "password:",
        "password\": \"",
        "passwd=",
        "pwd=",
    ];
    for pat in patterns {
        let mut search_from = 0;
        // ASCII-only lowercasing keeps byte offsets aligned with `out`; Unicode
        // lowercasing can change lengths ('İ') and slice mid-char -> panic.
        while let Some(rel_idx) = out[search_from..].to_ascii_lowercase().find(pat) {
            let idx = search_from + rel_idx;
            let start = idx + pat.len();
            let rest = &out[start..];
            let end = rest
                .find([',', '}', '&', '"', '\n', '\r'])
                .unwrap_or(rest.len());
            if end > 0 {
                out.replace_range(start..start + end, "[REDACTED]");
                search_from = start + "[REDACTED]".len();
            } else {
                search_from = start;
            }
        }
    }
    out
}

/// MakeWriter that redacts every event before it reaches the file appender.
#[derive(Clone)]
struct RedactingMakeWriter {
    inner: NonBlocking,
}

impl<'a> MakeWriter<'a> for RedactingMakeWriter {
    type Writer = RedactingWriter;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter {
            inner: self.inner.clone(),
        }
    }
}

struct RedactingWriter {
    inner: NonBlocking,
}

impl Write for RedactingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let redacted = redact_credentials(&String::from_utf8_lossy(buf));
        self.inner.write_all(redacted.as_bytes())?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

pub fn init_logging(log_dir: PathBuf) -> Result<(), String> {
    let _ = std::fs::create_dir_all(&log_dir);

    let file_appender = tracing_appender::rolling::daily(&log_dir, "streamy.log");
    let (non_blocking, _guard) = tracing_appender::non_blocking(file_appender);

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,streamy_core=debug,streamy_desktop=debug"));

    let file_layer = fmt::layer()
        .with_writer(RedactingMakeWriter {
            inner: non_blocking,
        })
        .with_ansi(false);

    let stdout_layer = fmt::layer().with_ansi(true);

    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(file_layer)
        .with(stdout_layer)
        .try_init();

    // Leak the guard so logging runs for process lifetime
    Box::leak(Box::new(_guard));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_redact_credentials() {
        let line = "Connecting with Authorization: Basic c291cmNlOnNlY3JldA== to server";
        let redacted = redact_credentials(line);
        assert!(!redacted.contains("c291cmNlOnNlY3JldA=="));
        assert!(redacted.contains("Basic [REDACTED]"));

        let line2 = "Profile config: password=SuperSecretPassword123&user=admin";
        let redacted2 = redact_credentials(line2);
        assert!(!redacted2.contains("SuperSecretPassword123"));
        assert!(redacted2.contains("password=[REDACTED]"));
    }

    #[test]
    fn redaction_survives_non_ascii_text() {
        // 'İ' lowercases to 3 bytes; byte offsets must not drift.
        let line = "İİİ profile Şiir Radyo password=gizli&x=1 Basic abc==";
        let r = redact_credentials(line);
        assert!(!r.contains("gizli"));
        assert!(!r.contains("abc=="));
        assert!(r.starts_with("İİİ profile Şiir Radyo"));
    }

    // ---- invariant hunt (11): for all strings containing Basic <b64> or
    // password=, the output never contains the secret. Hand-rolled xorshift
    // strategies; no new dev-dep (AGENTS.md: stdlib first).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
    }

    /// (11) Basic auth: the token after "Basic " up to whitespace/quote must
    /// never survive, for any surrounding text and any token charset.
    #[test]
    fn invariant_redact_basic_auth_always_strips_token() {
        let mut rng = Rng(0xC0DE_1234);
        let fillers = ["", "x", "ü", "İ", "\u{1F600}", "  ", ":::", "\"\""];
        for _case in 0..4000 {
            let pre = fillers[(rng.next() % fillers.len() as u64) as usize];
            let post = fillers[(rng.next() % fillers.len() as u64) as usize];
            // Token: base64-ish chars incl. weird ones; length 1..24.
            let tok_len = 1 + (rng.next() % 24) as usize;
            let tok: String = (0..tok_len)
                .map(|_| {
                    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/=="
                        [(rng.next() % 66) as usize] as char
                })
                .collect();
            let sep = if rng.next().is_multiple_of(2) {
                " "
            } else {
                "\n"
            };
            let msg = format!("{pre}Basic {tok}{sep}{post}");
            let out = redact_credentials(&msg);
            // The token sequence after "Basic " must be gone. Checking the bare
            // token would false-positive: single letters like 'E' appear inside
            // the literal "[REDACTED]". The invariant is the pair.
            assert!(
                !out.contains(&format!("Basic {tok}")),
                "secret leaked: {out} (token {tok})"
            );
            assert!(out.contains("Basic"));
        }
    }

    /// (11) password= / password: / passwd= / pwd= forms: value up to a
    /// terminator must never survive.
    #[test]
    fn invariant_redact_password_always_strips_value() {
        let mut rng = Rng(0xFEED_5678);
        let patterns = [
            "password=",
            "password:",
            "password\": \"",
            "passwd=",
            "pwd=",
        ];
        let terminators = ["", ",", "}", "&", "\"", "\n", "\r"];
        let fillers = ["", "x", "ü", "İ", "Şiir"];
        for _case in 0..4000 {
            let pat = patterns[(rng.next() % patterns.len() as u64) as usize];
            let term = terminators[(rng.next() % terminators.len() as u64) as usize];
            let pre = fillers[(rng.next() % fillers.len() as u64) as usize];
            let post = fillers[(rng.next() % fillers.len() as u64) as usize];
            let val_len = 1 + (rng.next() % 24) as usize;
            let val: String = (0..val_len)
                .map(|_| char::from_u32((rng.next() % 26 + 97) as u32).unwrap())
                .collect();
            let msg = format!("{pre}{pat}{val}{term}{post}");
            let out = redact_credentials(&msg);
            // Pattern+value pair must be gone; bare value can false-positive
            // on letters inside "[REDACTED]".
            assert!(
                !out.contains(&format!("{pat}{val}")),
                "password leaked: {out} (value {val})"
            );
        }
    }

    /// (11) Empty password value: `end > 0` guard means nothing is redacted;
    /// `password=` stays but there is no secret to leak. Pin totality (no
    /// panic, stable offsets) rather than redaction.
    #[test]
    fn invariant_redact_empty_and_hostile_inputs_total() {
        for s in [
            "",
            "Basic ",
            "Basic",
            "Basic  ",
            "password=",
            "password:",
            "pwd=",
            "İİİBasic abc\u{FFFD}password=x",
            "Basic abcpassword=xyz Basic tail",
            "password=password=password=",
            &"x".repeat(100_000),
        ] {
            let out = redact_credentials(s);
            assert!(out.len() >= s.len() / 2); // sane, no explosion
        }
        // Overlapping forms: Basic token that itself contains 'password='.
        let out = redact_credentials("Basic password=hunter2");
        assert!(!out.contains("hunter2"), "{out}");
    }
}
