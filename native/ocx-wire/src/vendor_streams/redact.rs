//! Pure Layer-1 secret and user-home-path redaction helpers matching
//! `src/lib/redact.ts` and `src/adapters/upstream-http-error.ts`.

pub const REDACTED_SECRET: &str = "[REDACTED]";

const CREDENTIAL_LABELS: [&str; 30] = [
    "copilot_session_token",
    "copilot-session-token",
    "session_token",
    "session-token",
    "sessiontoken",
    "x-openai-agent-assertion",
    "x-api-key",
    "x-opencodex-api-key",
    "x-goog-api-key",
    "x-amz-security-token",
    "x-dsh-auth-token",
    "api_key",
    "api-key",
    "apikey",
    "exa_api_key",
    "exa-api-key",
    "exaapikey",
    "access_token",
    "access-token",
    "accesstoken",
    "refresh_token",
    "refresh-token",
    "refreshtoken",
    "id_token",
    "id-token",
    "idtoken",
    "client_secret",
    "client-secret",
    "clientsecret",
    "authorization",
];

const EXTRA_HEADER_LABELS: [&str; 6] = [
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "password",
    "secret",
    "token",
];

/// Mask common secrets, credentials, JWTs, AWS ARNs, and labelled header/query values.
pub fn redact_secret_string(input: &str) -> String {
    let s = mask_colon_labelled_credentials(input);
    let s = mask_equals_labelled_credentials(&s);
    let s = mask_bearer_tokens(&s);
    let s = mask_jwts(&s);
    let s = mask_prefixed_tokens(&s);
    mask_aws_arns(&s)
}

/// Sanitize upstream error text by masking user home paths and secrets.
pub fn sanitize_upstream_error_text(input: &str) -> String {
    let s = mask_user_home_paths(input);
    redact_secret_string(&s)
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
}

fn is_jwt_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn match_credential_label(bytes: &[u8]) -> Option<usize> {
    for label in CREDENTIAL_LABELS.iter().chain(EXTRA_HEADER_LABELS.iter()) {
        let lb = label.as_bytes();
        if bytes.len() >= lb.len() && bytes[..lb.len()].eq_ignore_ascii_case(lb) {
            return Some(lb.len());
        }
    }
    None
}

fn mask_colon_labelled_credentials(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut cursor = 0usize;

    while i < bytes.len() {
        let prev_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
        if !prev_ok {
            i += 1;
            continue;
        }
        let quote_start = matches!(bytes[i], b'"' | b'\'');
        let label_start = if quote_start { i + 1 } else { i };
        if label_start >= bytes.len() {
            break;
        }
        if let Some(label_len) = match_credential_label(&bytes[label_start..]) {
            let label_bytes = &bytes[label_start..label_start + label_len];
            let mut after = label_start + label_len;
            if after < bytes.len() && matches!(bytes[after], b'"' | b'\'') {
                after += 1;
            }
            while after < bytes.len() && matches!(bytes[after], b' ' | b'\t') {
                after += 1;
            }
            if after < bytes.len() && bytes[after] == b':' {
                let after_colon = after + 1;
                let mut line_end = after_colon;
                while line_end < bytes.len() && !matches!(bytes[line_end], b'\r' | b'\n') {
                    line_end += 1;
                }
                let raw_value = &input[after_colon..line_end];
                if !raw_value.trim().is_empty() {
                    let gap_len = raw_value
                        .bytes()
                        .take_while(|&b| matches!(b, b' ' | b'\t'))
                        .count();
                    let is_auth = label_bytes.eq_ignore_ascii_case(b"authorization")
                        || label_bytes.eq_ignore_ascii_case(b"proxy-authorization");
                    let tv_bytes = &raw_value.as_bytes()[gap_len..];
                    let bearer_prefix = if is_auth
                        && tv_bytes.len() > 6
                        && tv_bytes[..6].eq_ignore_ascii_case(b"bearer")
                        && matches!(tv_bytes[6], b' ' | b'\t')
                    {
                        "Bearer "
                    } else {
                        ""
                    };
                    out.push_str(&input[cursor..after_colon]);
                    out.push_str(&raw_value[..gap_len]);
                    out.push_str(bearer_prefix);
                    out.push_str(REDACTED_SECRET);
                    cursor = line_end;
                    i = line_end;
                    continue;
                }
            }
        }
        i += 1;
    }
    out.push_str(&input[cursor..]);
    out
}

fn mask_equals_labelled_credentials(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut cursor = 0usize;
    while i < bytes.len() {
        let prev_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
        if prev_ok
            && let Some(label_len) = match_credential_label(&bytes[i..])
            && bytes.get(i + label_len) == Some(&b'=')
        {
            let val_start = i + label_len + 1;
            let mut val_end = val_start;
            while val_end < bytes.len()
                && !matches!(
                    bytes[val_end],
                    b'&' | b';' | b'\r' | b'\n' | b' ' | b'\t' | b'"' | b'\'' | b','
                )
            {
                val_end += 1;
            }
            if val_end > val_start {
                out.push_str(&input[cursor..val_start]);
                out.push_str(REDACTED_SECRET);
                cursor = val_end;
                i = val_end;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&input[cursor..]);
    out
}

fn mask_bearer_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut cursor = 0usize;
    while i + 7 <= bytes.len() {
        let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if prev_ok
            && bytes[i..i + 6].eq_ignore_ascii_case(b"bearer")
            && matches!(bytes[i + 6], b' ' | b'\t')
        {
            let mut tok_start = i + 6;
            while tok_start < bytes.len() && matches!(bytes[tok_start], b' ' | b'\t') {
                tok_start += 1;
            }
            let mut tok_end = tok_start;
            while tok_end < bytes.len() && is_token_byte(bytes[tok_end]) {
                tok_end += 1;
            }
            if tok_end - tok_start >= 8 {
                out.push_str(&input[cursor..tok_start]);
                out.push_str(REDACTED_SECRET);
                cursor = tok_end;
                i = tok_end;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&input[cursor..]);
    out
}

fn mask_jwts(input: &str) -> String {
    if !input.contains("eyJ") {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut cursor = 0usize;
    while i + 3 <= bytes.len() {
        let prev_ok = i == 0 || !is_jwt_byte(bytes[i - 1]);
        if prev_ok && &bytes[i..i + 3] == b"eyJ" {
            let mut seg1_end = i + 3;
            while seg1_end < bytes.len() && is_jwt_byte(bytes[seg1_end]) {
                seg1_end += 1;
            }
            if seg1_end - (i + 3) >= 8 && bytes.get(seg1_end) == Some(&b'.') {
                let seg2_start = seg1_end + 1;
                let mut seg2_end = seg2_start;
                while seg2_end < bytes.len() && is_jwt_byte(bytes[seg2_end]) {
                    seg2_end += 1;
                }
                if seg2_end - seg2_start >= 8 && bytes.get(seg2_end) == Some(&b'.') {
                    let mut seg3_end = seg2_end + 1;
                    while seg3_end < bytes.len() && is_jwt_byte(bytes[seg3_end]) {
                        seg3_end += 1;
                    }
                    out.push_str(&input[cursor..i]);
                    out.push_str(REDACTED_SECRET);
                    cursor = seg3_end;
                    i = seg3_end;
                    continue;
                }
            }
            i = seg1_end;
            continue;
        }
        i += 1;
    }
    out.push_str(&input[cursor..]);
    out
}

fn mask_prefixed_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut cursor = 0usize;
    while i < bytes.len() {
        let prev_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
        if prev_ok && let Some(end) = match_known_token_prefix(bytes, i) {
            out.push_str(&input[cursor..i]);
            out.push_str(REDACTED_SECRET);
            cursor = end;
            i = end;
            continue;
        }
        i += 1;
    }
    out.push_str(&input[cursor..]);
    out
}

fn match_known_token_prefix(bytes: &[u8], start: usize) -> Option<usize> {
    let rest = &bytes[start..];
    if rest.starts_with(b"sk-") && rest.get(3).is_some_and(u8::is_ascii_alphanumeric) {
        let mut end = start + 4;
        while end < bytes.len()
            && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'.' | b'_' | b'-'))
        {
            end += 1;
        }
        if end - start >= 10 {
            return Some(end);
        }
    }
    if rest.len() >= 12
        && rest[0] == b'g'
        && rest[1] == b'h'
        && matches!(rest[2], b'p' | b'o' | b'u' | b's' | b'r')
        && rest[3] == b'_'
    {
        let mut end = start + 4;
        while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            end += 1;
        }
        if end - (start + 4) >= 8 {
            return Some(end);
        }
    }
    if rest.starts_with(b"github_pat_") {
        let mut end = start + 11;
        while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            end += 1;
        }
        if end - (start + 11) >= 20 {
            return Some(end);
        }
    }
    if rest.starts_with(b"ocxrw_") || rest.starts_with(b"ocx_") {
        let mut end = start;
        while end < bytes.len() && is_jwt_byte(bytes[end]) {
            end += 1;
        }
        if end - start >= 24 {
            return Some(end);
        }
    }
    None
}

fn mask_aws_arns(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut cursor = 0usize;
    while i + 8 <= bytes.len() {
        let prev_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
        if prev_ok && &bytes[i..i + 8] == b"arn:aws:" {
            let mut end = i + 8;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric()
                    || matches!(
                        bytes[end],
                        b'_' | b'/' | b':' | b'+' | b'=' | b',' | b'.' | b'@' | b'-'
                    ))
            {
                end += 1;
            }
            if end > i + 8 && bytes[i..end].iter().filter(|&&b| b == b':').count() >= 5 {
                out.push_str(&input[cursor..i]);
                out.push_str(REDACTED_SECRET);
                cursor = end;
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&input[cursor..]);
    out
}

fn mask_user_home_paths(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut cursor = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"/root/") {
            let mut path_end = i + 6;
            while path_end < bytes.len()
                && !bytes[path_end].is_ascii_whitespace()
                && !matches!(bytes[path_end], b'"' | b'\'' | b';' | b',' | b')' | b']')
            {
                path_end += 1;
            }
            out.push_str(&input[cursor..i]);
            out.push_str("[REDACTED_PATH]");
            cursor = path_end;
            i = path_end;
            continue;
        }
        if let Some((prefix_len, sep)) = match_home_prefix(bytes, i) {
            let user_start = i + prefix_len;
            let mut user_end = user_start;
            while user_end < bytes.len()
                && bytes[user_end] != sep
                && !bytes[user_end].is_ascii_whitespace()
                && !matches!(bytes[user_end], b'"' | b'\'' | b';' | b',' | b')' | b']')
            {
                user_end += 1;
            }
            if user_end > user_start {
                out.push_str(&input[cursor..user_start]);
                out.push_str("[USER]");
                cursor = user_end;
                i = user_end;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&input[cursor..]);
    out
}

fn match_home_prefix(bytes: &[u8], i: usize) -> Option<(usize, u8)> {
    let rest = &bytes[i..];
    if rest.starts_with(b"/Users/") {
        return Some((7, b'/'));
    }
    if rest.starts_with(b"/home/") {
        return Some((6, b'/'));
    }
    if (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        && rest.len() >= 9
        && rest[0].is_ascii_alphabetic()
        && rest[1] == b':'
        && rest[2] == b'\\'
        && rest[3..8].eq_ignore_ascii_case(b"users")
        && rest[8] == b'\\'
    {
        return Some((9, b'\\'));
    }
    None
}
