//! Pure request-target + auth-header derivation for a resolved candidate
//! (design §4, spec §13/§17).
//!
//! Given a [`Candidate`] (a `Deployment` joined to its `Provider`), these
//! helpers compute the effective endpoint (`Deployment.endpoint_override`
//! overrides `Provider.base_url`), the effective protocol (`Deployment.protocol`
//! overrides `Provider.protocol`), the routed URL for that protocol, and the
//! auth header *shape* from [`Authentication`].
//!
//! Auth derivation is pure: the caller passes the already-resolved secret value
//! (from the existing secret machinery — the gateway never stores secrets
//! itself). The returned [`AuthHeader`] redacts its value in `Debug` output so a
//! credential can never leak through diagnostics or logs (spec §13).

use std::fmt;

use umr_core::protocol::ProtocolId;
use umr_core::provider::Authentication;
use umr_providers::endpoint_url;

use crate::resolver::Candidate;

/// Effective endpoint for a candidate: `endpoint_override` wins over `base_url`.
pub fn effective_endpoint(candidate: &Candidate) -> &str {
    candidate
        .deployment
        .endpoint_override
        .as_deref()
        .unwrap_or(&candidate.provider.base_url)
}

/// Effective protocol for a candidate (`Deployment.protocol` override or the
/// provider's own protocol).
pub fn effective_protocol(candidate: &Candidate) -> &ProtocolId {
    candidate.protocol()
}

/// Route a candidate to the full request URL for its effective protocol.
///
/// * `openai-chat-completions` / `openai-compatible` → `{base}/v1/chat/completions`
///   (a base that already ends in `/v1` is not doubled).
/// * `openai-responses` → `{base}/v1/responses`.
/// * `anthropic-messages` → `{base}/v1/messages`.
/// * `gemini` → `{base}/v1beta/models/{model_id}:generateContent`.
/// * Any other protocol → the effective endpoint unchanged.
pub fn route_url(candidate: &Candidate) -> String {
    let base = effective_endpoint(candidate);
    let protocol = effective_protocol(candidate);

    if protocol == &ProtocolId::openai_chat() || protocol == &ProtocolId::openai_compatible() {
        endpoint_url(base, "chat/completions")
    } else if protocol == &ProtocolId::openai_responses() {
        endpoint_url(base, "responses")
    } else if protocol == &ProtocolId::anthropic_messages() {
        endpoint_url(base, "messages")
    } else if protocol == &ProtocolId::gemini() {
        let base = base.trim_end_matches('/');
        let base = base.strip_suffix("/v1beta").unwrap_or(base);
        format!(
            "{base}/v1beta/models/{}:generateContent",
            candidate.deployment.model_id
        )
    } else {
        base.to_string()
    }
}

/// Route a candidate to its streaming endpoint.
///
/// Gemini has a distinct streaming method (`:streamGenerateContent?alt=sse`);
/// all other protocols stream from their normal routed URL (`route_url`).
pub fn route_url_stream(candidate: &Candidate) -> String {
    let protocol = effective_protocol(candidate);
    if protocol == &ProtocolId::gemini() {
        let base = effective_endpoint(candidate);
        let base = base.trim_end_matches('/');
        let base = base.strip_suffix("/v1beta").unwrap_or(base);
        format!(
            "{base}/v1beta/models/{}:streamGenerateContent?alt=sse",
            candidate.deployment.model_id
        )
    } else {
        route_url(candidate)
    }
}

/// A derived auth header. Its `Debug` impl redacts the value so credentials
/// never leak through logs or diagnostics (spec §13).
#[derive(Clone, PartialEq, Eq)]
pub struct AuthHeader {
    /// Header name (e.g. `Authorization`).
    pub name: String,
    /// Full header value, including the scheme (e.g. `Bearer <token>`).
    pub value: String,
}

impl fmt::Debug for AuthHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthHeader")
            .field("name", &self.name)
            .field("value", &"<redacted>")
            .finish()
    }
}

/// Derive the auth headers for `authentication`, given an optional already-resolved
/// secret value.
///
/// * `None` → no headers.
/// * `Bearer` → `Authorization: Bearer <secret>` when a secret is supplied.
/// * `Basic` → `Authorization: Basic <base64(secret)>` when a secret is supplied.
/// * `Other(value)` → headers from `{"headers": {name: value}}` or a flat
///   string-valued object (provider-specific auth).
///
/// Missing secrets yield no header rather than a malformed one.
pub fn auth_headers(
    authentication: &Authentication,
    resolved_secret: Option<&str>,
) -> Vec<AuthHeader> {
    match authentication {
        Authentication::None => Vec::new(),
        Authentication::Bearer { .. } => match resolved_secret {
            Some(secret) if !secret.is_empty() => vec![AuthHeader {
                name: "Authorization".to_string(),
                value: format!("Bearer {secret}"),
            }],
            _ => Vec::new(),
        },
        Authentication::Basic { .. } => match resolved_secret {
            Some(secret) if !secret.is_empty() => vec![AuthHeader {
                name: "Authorization".to_string(),
                value: format!("Basic {}", base64_encode(secret.as_bytes())),
            }],
            _ => Vec::new(),
        },
        Authentication::Other(value) => headers_from_other(value),
    }
}

/// Extract provider-specific headers from an `Authentication::Other` value.
fn headers_from_other(value: &serde_json::Value) -> Vec<AuthHeader> {
    let map = value
        .get("headers")
        .and_then(serde_json::Value::as_object)
        .or_else(|| value.as_object());
    let Some(map) = map else {
        return Vec::new();
    };
    map.iter()
        .filter_map(|(name, value)| {
            value.as_str().map(|v| AuthHeader {
                name: name.clone(),
                value: v.to_string(),
            })
        })
        .collect()
}

/// Minimal RFC 4648 base64 encoder (standard alphabet, `=` padding) used for
/// Basic-auth credentials without pulling in a dependency.
fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use umr_core::deployment::Deployment;
    use umr_core::provider::Provider;

    fn candidate(protocol: ProtocolId, base_url: &str) -> Candidate {
        Candidate {
            key: "d1".to_string(),
            deployment: Deployment::new("model-x", "prov", "prov/model-x"),
            provider: Provider::hosted("Prov", protocol, base_url, Authentication::None),
        }
    }

    #[test]
    fn route_url_joins_paths_without_doubling_v1() {
        let with_v1 = candidate(ProtocolId::openai_chat(), "http://host:8000/v1");
        assert_eq!(route_url(&with_v1), "http://host:8000/v1/chat/completions");
        let without_v1 = candidate(ProtocolId::openai_chat(), "http://host:8000");
        assert_eq!(
            route_url(&without_v1),
            "http://host:8000/v1/chat/completions"
        );
        let responses = candidate(ProtocolId::openai_responses(), "https://api.example.com/v1");
        assert_eq!(
            route_url(&responses),
            "https://api.example.com/v1/responses"
        );
        let anthropic = candidate(
            ProtocolId::anthropic_messages(),
            "https://api.anthropic.com",
        );
        assert_eq!(
            route_url(&anthropic),
            "https://api.anthropic.com/v1/messages"
        );
        let gemini = candidate(
            ProtocolId::gemini(),
            "https://generativelanguage.googleapis.com",
        );
        assert_eq!(
            route_url(&gemini),
            "https://generativelanguage.googleapis.com/v1beta/models/prov/model-x:generateContent"
        );
        let unknown = candidate(ProtocolId("custom".to_string()), "http://host/custom");
        assert_eq!(route_url(&unknown), "http://host/custom");
    }

    #[test]
    fn endpoint_override_and_protocol_override_win() {
        let mut c = candidate(ProtocolId::openai_chat(), "http://provider/v1");
        c.deployment.endpoint_override = Some("http://override:9000/v1".to_string());
        c.deployment.protocol = Some(ProtocolId::anthropic_messages());
        assert_eq!(effective_endpoint(&c), "http://override:9000/v1");
        assert_eq!(effective_protocol(&c), &ProtocolId::anthropic_messages());
        assert_eq!(route_url(&c), "http://override:9000/v1/messages");
    }

    #[test]
    fn auth_headers_cover_none_bearer_basic_and_other() {
        assert!(auth_headers(&Authentication::None, Some("secret")).is_empty());

        let bearer = Authentication::Bearer {
            secret_ref: umr_core::secret::SecretRef::keychain("k"),
        };
        let headers = auth_headers(&bearer, Some("tok"));
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].name, "Authorization");
        assert_eq!(headers[0].value, "Bearer tok");
        // Missing secret yields no malformed header.
        assert!(auth_headers(&bearer, None).is_empty());

        let basic = Authentication::Basic {
            secret_ref: umr_core::secret::SecretRef::keychain("k"),
        };
        let headers = auth_headers(&basic, Some("Aladdin:open sesame"));
        assert_eq!(headers[0].value, "Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==");

        let other = Authentication::Other(serde_json::json!({
            "headers": {"X-Api-Key": "abc"}
        }));
        let headers = auth_headers(&other, None);
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].name, "X-Api-Key");
        assert_eq!(headers[0].value, "abc");
    }

    #[test]
    fn auth_header_debug_redacts_value() {
        let header = AuthHeader {
            name: "Authorization".to_string(),
            value: "Bearer super-secret-token".to_string(),
        };
        let debug = format!("{header:?}");
        assert!(debug.contains("Authorization"));
        assert!(!debug.contains("super-secret-token"));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn base64_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }
}
