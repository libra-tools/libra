// Both engines consume these definitions; constructing a streaming executor
// must not initialize the full legacy regex set as an accidental side effect.
pub(super) const DEFAULT_RULE_PATTERNS: &[(&str, &str)] = &[
    // AWS access keys: the `AKIA` / `ASIA` / `AGPA` family.
    (
        "aws-access-key-id",
        r"\b(?:AKIA|ASIA|AGPA|AIDA|AROA|AIPA|ANPA|ANVA|ASCA)[0-9A-Z]{16}\b",
    ),
    // GitHub PATs and OAuth tokens.
    (
        "github-token",
        r"\b(?:ghp|gho|ghu|ghs|ghr)_[0-9A-Za-z]{36,251}\b",
    ),
    // GitHub fine-grained PATs (`github_pat_…`).
    (
        "github-fine-grained-pat",
        r"\bgithub_pat_[0-9A-Za-z_]{20,}\b",
    ),
    // AWS secret access key — appears next to `aws_secret_access_key`,
    // `secret_access_key`, or as the second half of `access_key:secret`
    // pairs. Keyed off the `aws_secret_access_key=…` / similar literal
    // because a bare 40-char base64 string is far too noisy to redact
    // unconditionally.
    (
        "aws-secret-access-key",
        r"(?i)(?:aws[_-]?secret[_-]?access[_-]?key|secret[_-]?access[_-]?key)\s*[:=]\s*[A-Za-z0-9/+=]{40}",
    ),
    // Slack bot/user/legacy tokens.
    ("slack-token", r"\bxox[abprs]-[0-9A-Za-z-]{10,72}\b"),
    // Google API keys.
    ("google-api-key", r"\bAIza[0-9A-Za-z_-]{35}\b"),
    // Anthropic API keys (`sk-ant-…`). MUST come BEFORE the bare
    // `sk-…` OpenAI rule below — the OpenAI pattern is a strict
    // superset of the Anthropic shape (both start `sk-`), so without
    // this earlier rule Anthropic keys would be silently mistagged
    // as `openai-api-key`.
    ("anthropic-api-key", r"\bsk-ant-[0-9A-Za-z_-]{20,}\b"),
    // OpenAI API keys (current "sk-..." family — both legacy and project keys).
    ("openai-api-key", r"\bsk-[0-9A-Za-z_-]{20,}\b"),
    // Generic JWTs (header.payload.signature).
    (
        "jwt",
        r"\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b",
    ),
    // Postgres / MySQL connection URIs with embedded credentials.
    (
        "credential-uri",
        r"(?i)\b(?:postgres|postgresql|mysql|mongodb|redis|amqp|amqps)://[^\s/@:]+:[^\s/@]+@[^\s]+",
    ),
    // Google service-account JSON `private_key` field. JSON pretty-
    // printers escape the BEGIN/END markers; this rule catches both the
    // raw and the JSON-escaped forms by anchoring on `\"private_key\"`.
    // MUST come BEFORE the bare `private-key-pem` rule below — the
    // bare PEM rule matches the inner armoured key first otherwise,
    // which produces `<REDACTED:private-key-pem>` for the inner span
    // and never gives this more-specific JSON-aware rule a chance.
    // JSON string atoms keep escaped quotes inside the value while stopping
    // at its actual closing quote. Lazy headers cannot swallow a completed
    // key and search subsequent records for another END marker.
    (
        "google-service-account-private-key",
        r#""private_key"\s*:\s*"-----BEGIN (?:\\[\s\S]|[^"\\])*?PRIVATE KEY-----(?:\\[\s\S]|[^"\\])*?-----END (?:\\[\s\S]|[^"\\])*?PRIVATE KEY-----(?:\\[\s\S]|[^"\\])*""#,
    ),
    // Private-key PEM headers — match the marker, not the body, so the
    // replacement collapses the entire armoured key into a placeholder.
    (
        "private-key-pem",
        r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----",
    ),
    // Stripe live + test secrets (rk_, sk_, pk_ — pk is publishable but
    // still high-signal in transcripts).
    (
        "stripe-key",
        r"\b(?:sk|rk|pk)_(?:live|test)_[0-9A-Za-z]{20,}\b",
    ),
    // Twilio Account SID. The `AC`/`SK` prefix plus 32 hex is the
    // documented format. The 32-hex-only Auth Token is intentionally
    // NOT matched here — bare hex strings of that length are too noisy
    // to redact unconditionally without a keyword anchor.
    ("twilio-account-sid", r"\b(?:AC|SK)[0-9a-fA-F]{32}\b"),
    // SendGrid API keys (`SG.<24>.<43>`).
    (
        "sendgrid-api-key",
        r"\bSG\.[A-Za-z0-9_-]{20,}\.[A-Za-z0-9_-]{30,}\b",
    ),
    // Mailgun keys (`key-<hex>` legacy style and the new `key-…`).
    ("mailgun-api-key", r"\bkey-[0-9a-fA-F]{32}\b"),
    // npm automation tokens — both legacy `npm_…` and `npm-…` shapes.
    ("npm-token", r"\bnpm_[0-9A-Za-z]{32,}\b"),
    // PyPI upload tokens (`pypi-…`).
    ("pypi-token", r"\bpypi-[A-Za-z0-9_-]{32,}\b"),
    // GitLab personal/access tokens — `glpat-` prefix is the modern PAT
    // shape; older deploy tokens follow `gldt-`.
    ("gitlab-pat", r"\b(?:glpat|gldt)-[0-9A-Za-z_-]{20,}\b"),
    // Atlassian API tokens commonly start with `ATATT`. Conservative
    // length bound to dodge stray words.
    ("atlassian-api-token", r"\bATATT[0-9A-Za-z_-]{32,}\b"),
    // Cloudflare API tokens — opaque random strings; we anchor off the
    // common `Bearer <40 char>` shape inside `Authorization` headers
    // because a bare token is too noisy to redact unconditionally.
    (
        "cloudflare-bearer",
        r"(?i)Authorization:\s*Bearer\s+[A-Za-z0-9_-]{40}\b",
    ),
    // (`google-service-account-private-key` rule lives earlier, ahead
    // of the bare `private-key-pem` rule, so the JSON wrapper takes
    // precedence over the inner armoured key. Don't add a second copy
    // here.)
    // (Heroku API keys are UUID-shaped — too generic to redact safely
    // without a lookaround. The `regex` crate does not support
    // lookahead/lookbehind, so a naive `(?=heroku)` pattern would
    // poison `DEFAULT_RULES` on first use. Skipped intentionally.)
    // Hugging Face hub tokens (`hf_…`).
    ("huggingface-token", r"\bhf_[A-Za-z0-9]{32,}\b"),
    // DigitalOcean PATs (`dop_v1_…`).
    ("digitalocean-pat", r"\bdop_v1_[A-Za-z0-9]{40,}\b"),
    // Telegram bot tokens — `<numeric>:<35 alnum>`. We don't anchor on
    // a leading `\b` because tokens commonly appear as URL substrings
    // like `https://api.telegram.org/bot<token>/getMe`, where there
    // is no word boundary between `bot` and the digits. The character
    // class `[A-Za-z0-9_-]` is greedy so it stops naturally at the
    // first non-class character (e.g. `/`).
    ("telegram-bot-token", r"\d{8,11}:[A-Za-z0-9_-]{30,}"),
    // Discord bot tokens — three dot-separated base64ish parts.
    (
        "discord-bot-token",
        r"\b[MN][A-Za-z\d]{23}\.[\w-]{6}\.[\w-]{27,}\b",
    ),
    // High-entropy `password` / `secret_key` literals in shell-style
    // env files. Bound is 32+ chars rather than 16 to dodge benign
    // 16-char tokens that show up in test fixtures, UUID-like names,
    // and DB connection-pool defaults — Codex Phase 3 review flagged
    // the previous {16,} as too aggressive.
    (
        "env-password-assignment",
        r#"(?i)(?:password|passwd|secret_key|api_secret)\s*[:=]\s*['"]?[A-Za-z0-9._/+=-]{32,}['"]?"#,
    ),
];
