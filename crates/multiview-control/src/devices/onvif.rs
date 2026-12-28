//! ONVIF management foundations (ADR-0062): bounded SOAP parsing and trusted
//! endpoint validation. This module does not perform network I/O or writes.

use std::net::IpAddr;

use multiview_config::device::net_guard;
use serde::{Deserialize, Serialize};

/// Maximum retained XML response size from an untrusted ONVIF endpoint.
pub const MAX_SOAP_BYTES: usize = 256 * 1024;
/// Maximum number of ONVIF profiles retained from a device response.
pub const MAX_PROFILES: usize = 64;

/// A vetted HTTP(S) endpoint for an operator-entered camera address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnvifEndpoint {
    base_url: url::Url,
}

impl OnvifEndpoint {
    /// Parse and screen an ONVIF endpoint before any credentials or I/O.
    ///
    /// # Errors
    ///
    /// Returns an error when the URL is malformed or its address is blocked.
    pub fn parse(address: &str, policy: &net_guard::DialPolicy) -> Result<Self, OnvifError> {
        let normalized = if address.contains("://") {
            address.to_owned()
        } else {
            format!("http://{address}")
        };
        let url = url::Url::parse(&normalized).map_err(|_| OnvifError::InvalidEndpoint)?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(OnvifError::InvalidEndpoint);
        }
        match url.host().ok_or(OnvifError::InvalidEndpoint)? {
            url::Host::Ipv4(ip) => net_guard::screen_ip(IpAddr::V4(ip), policy)
                .map_err(|_| OnvifError::BlockedEndpoint)?,
            url::Host::Ipv6(ip) => net_guard::screen_ip(IpAddr::V6(ip), policy)
                .map_err(|_| OnvifError::BlockedEndpoint)?,
            url::Host::Domain(name)
                if name.is_empty() || name.len() > 253 || name.ends_with('.') =>
            {
                return Err(OnvifError::InvalidEndpoint)
            }
            url::Host::Domain(_) => {}
        }
        Ok(Self { base_url: url })
    }

    /// Return the endpoint without credentials or responder-controlled paths.
    #[must_use]
    pub fn base_url(&self) -> &url::Url {
        &self.base_url
    }
}

/// ONVIF probe outcome categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProbeOutcome {
    /// The endpoint returned an ONVIF SOAP response.
    Onvif,
    /// The endpoint did not respond within the request budget.
    Unreachable,
    /// The endpoint response did not identify ONVIF.
    NotOnvif,
    /// Authenticated ONVIF reads were rejected.
    AuthFailed,
}

/// Capability advertisement; missing services are never inferred.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnvifCapabilities {
    /// The Media service is available.
    pub media: bool,
    /// The Media2 service is available.
    pub media2: bool,
    /// The Imaging service is available.
    pub imaging: bool,
    /// The PTZ service is available.
    pub ptz: bool,
}

/// A bounded profile summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaProfile {
    /// Profile token, bounded before retention.
    pub token: String,
    /// Profile name, bounded before retention.
    pub name: String,
    /// Profile's video resolution, if advertised.
    pub resolution: Option<Resolution>,
}

/// Video dimensions advertised by an encoder configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resolution {
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
}

impl Resolution {
    /// Reject zero and implausibly large dimensions.
    ///
    /// # Errors
    ///
    /// Returns an error when a dimension is zero or exceeds 16,384 pixels.
    pub fn validate(self) -> Result<Self, OnvifError> {
        if self.width == 0 || self.height == 0 || self.width > 16384 || self.height > 16384 {
            Err(OnvifError::InvalidResolution)
        } else {
            Ok(self)
        }
    }
}

/// Safe model errors; they never include an untrusted response body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum OnvifError {
    /// Address is malformed or uses a forbidden scheme or authority.
    #[error("invalid ONVIF endpoint")]
    InvalidEndpoint,
    /// Endpoint is blocked by the outbound dial policy.
    #[error("ONVIF endpoint is blocked by dial policy")]
    BlockedEndpoint,
    /// SOAP body exceeded its hard size limit.
    #[error("ONVIF SOAP response exceeds size limit")]
    ResponseTooLarge,
    /// SOAP body is not valid UTF-8.
    #[error("ONVIF SOAP response is not valid UTF-8")]
    InvalidEncoding,
    /// Response is not a SOAP envelope.
    #[error("ONVIF response is not a SOAP envelope")]
    InvalidSoap,
    /// Resolution is outside accepted bounds.
    #[error("invalid ONVIF resolution")]
    InvalidResolution,
}

/// Validate response size and SOAP envelope marker before parsing.
///
/// # Errors
///
/// Returns an error when the response is too large, is not UTF-8, or is not SOAP.
pub fn validate_soap_body(body: &[u8]) -> Result<&str, OnvifError> {
    if body.len() > MAX_SOAP_BYTES {
        return Err(OnvifError::ResponseTooLarge);
    }
    let text = std::str::from_utf8(body).map_err(|_| OnvifError::InvalidEncoding)?;
    if !text.contains("Envelope") || !text.contains("http://www.w3.org/2003/05/soap-envelope") {
        return Err(OnvifError::InvalidSoap);
    }
    Ok(text)
}

/// Bound profile count and responder-controlled fields.
pub fn bound_profiles(profiles: impl IntoIterator<Item = MediaProfile>) -> Vec<MediaProfile> {
    profiles
        .into_iter()
        .take(MAX_PROFILES)
        .map(|mut p| {
            p.token.truncate(128);
            p.name.truncate(128);
            p.resolution = p.resolution.and_then(|r| r.validate().ok());
            p
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn endpoint_trust_checks() {
        let p = net_guard::DialPolicy::allow_lan();
        assert_eq!(
            OnvifEndpoint::parse("127.0.0.1", &p).unwrap_err(),
            OnvifError::BlockedEndpoint
        );
        assert_eq!(
            OnvifEndpoint::parse("file:///etc/passwd", &p).unwrap_err(),
            OnvifError::InvalidEndpoint
        );
        assert_eq!(
            OnvifEndpoint::parse("user:pass@192.168.1.4", &p).unwrap_err(),
            OnvifError::InvalidEndpoint
        );
        assert!(OnvifEndpoint::parse("192.168.1.4:80", &p).is_ok());
        assert!(OnvifEndpoint::parse("https://[fd00::10]:8443", &p).is_ok());
    }
    #[test]
    fn soap_validation_is_bounded() {
        assert_eq!(
            validate_soap_body(b"<x/>").unwrap_err(),
            OnvifError::InvalidSoap
        );
        assert_eq!(
            validate_soap_body(&vec![b'x'; MAX_SOAP_BYTES + 1]).unwrap_err(),
            OnvifError::ResponseTooLarge
        );
        assert!(validate_soap_body(
            b"<s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\"/>"
        )
        .is_ok());
    }
    #[test]
    fn profile_and_resolution_bounds_hold() {
        let profiles = bound_profiles((0..MAX_PROFILES + 3).map(|i| MediaProfile {
            token: format!("{i}"),
            name: "camera".into(),
            resolution: Some(Resolution {
                width: 1920,
                height: 1080,
            }),
        }));
        assert_eq!(profiles.len(), MAX_PROFILES);
        assert!(Resolution {
            width: 0,
            height: 720
        }
        .validate()
        .is_err());
    }
}
