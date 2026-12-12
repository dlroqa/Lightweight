//! Links as they may be shown: in an error, a log line, a job or a file.
//!
//! A model link can carry a secret two ways: a token in its query string
//! (`?token=…`, a pre-signed `X-Amz-Signature=…`) or credentials before its
//! host (`https://user:password@host/…`). Neither may reach anything a person
//! or another program reads. What remains — scheme, host, port and path — is
//! what diagnosing a failed download needs.

/// `url` with its credentials, query string and fragment removed.
///
/// Something that does not parse as a URL is not echoed back at all: there is
/// no telling which part of it is the secret.
pub fn redact_url(url: &str) -> String {
    let Ok(mut parsed) = reqwest::Url::parse(url) else {
        return "the link".to_owned();
    };
    // Both fail only for URLs that cannot have credentials, which then have
    // none to remove.
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.set_query(None);
    parsed.set_fragment(None);
    parsed.to_string()
}

/// A request error as text, without the URL `reqwest` appends to it.
///
/// `reqwest::Error`'s `Display` ends with `for url (<the whole URL>)`, query
/// and credentials included. The cause underneath (a refused connection, a
/// TLS failure) is kept, because it is the useful part of the message.
pub fn describe_request_error(err: reqwest::Error) -> String {
    let err = err.without_url();
    let mut text = err.to_string();
    let mut source = std::error::Error::source(&err);
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_query_and_fragment_are_removed() {
        assert_eq!(
            redact_url("https://user:pw@example.com:8443/o/r/m.gguf?token=sekrit&x=1#frag"),
            "https://example.com:8443/o/r/m.gguf"
        );
        assert_eq!(
            redact_url("https://example.com/m.gguf?X-Amz-Signature=abc"),
            "https://example.com/m.gguf"
        );
        assert_eq!(
            redact_url("https://user@example.com/m.gguf"),
            "https://example.com/m.gguf"
        );
    }

    #[test]
    fn a_clean_link_is_unchanged() {
        assert_eq!(
            redact_url("https://huggingface.co/o/r/resolve/main/m.gguf"),
            "https://huggingface.co/o/r/resolve/main/m.gguf"
        );
    }

    #[test]
    fn something_that_is_not_a_url_is_never_echoed() {
        assert_eq!(redact_url("not a url ?token=sekrit"), "the link");
    }
}
