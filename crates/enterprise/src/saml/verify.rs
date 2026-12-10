use super::assertion::{SamlAssertion, SamlParser, VerifiedSamlAssertion};
use super::redis_replay::AsyncSamlReplayCache;
use chrono::{DateTime, Utc};
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
use thiserror::Error;

/// SAML processing and validation errors.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SamlError {
    /// The XML structure was missing essential SAML tags or malformed.
    #[error("malformed SAML assertion: {0}")]
    Malformed(String),

    /// Assertion timestamp has expired.
    #[error("assertion expired at {not_on_or_after}, current timestamp is {current}")]
    Expired {
        /// Expiry timestamp.
        not_on_or_after: u64,
        /// Current timestamp.
        current: u64,
    },

    /// Assertion is not yet valid.
    #[error("assertion not valid before {not_before}, current timestamp is {current}")]
    NotYetValid {
        /// Start timestamp.
        not_before: u64,
        /// Current timestamp.
        current: u64,
    },

    /// The recipient audience did not match this service provider.
    #[error("audience mismatch: expected '{expected}', received '{received}'")]
    AudienceMismatch {
        /// Expected audience.
        expected: String,
        /// Received audience.
        received: String,
    },

    /// Digital signature verification failed.
    #[error("signature verification failed: {0}")]
    InvalidSignature(String),

    /// Missing mandatory signature verifier.
    #[error("signature verification required: missing signature verifier")]
    MissingSignatureVerifier,

    /// The distributed replay store could not be reached.
    ///
    /// Opaque on purpose: the underlying Redis error may contain host names or
    /// credentials and is only ever logged.
    #[error("SAML replay protection is unavailable")]
    ReplayStoreUnavailable,

    /// Identity provider issuer mismatch.
    #[error("issuer mismatch: expected '{expected}', received '{received}'")]
    IssuerMismatch {
        /// Expected issuer.
        expected: String,
        /// Received issuer.
        received: String,
    },

    /// SAML destination endpoint mismatch.
    #[error("destination mismatch: expected '{expected}', received '{received}'")]
    DestinationMismatch {
        /// Expected destination.
        expected: String,
        /// Received destination.
        received: String,
    },

    /// Possible XML signature wrapping attack detected.
    #[error("signature wrapping attack detected: {0}")]
    SignatureWrappingDetected(String),

    /// Missing mandatory expiration condition.
    #[error("missing mandatory NotOnOrAfter condition in SAML assertion")]
    MissingExpirationCondition,

    /// SubjectConfirmationData Recipient mismatch.
    #[error("recipient mismatch: expected '{expected}', received '{received}'")]
    RecipientMismatch {
        /// Expected recipient.
        expected: String,
        /// Received recipient.
        received: String,
    },

    /// InResponseTo correlation ID mismatch.
    #[error("InResponseTo mismatch: expected '{expected}', received '{received}'")]
    InResponseToMismatch {
        /// Expected correlation ID.
        expected: String,
        /// Received correlation ID.
        received: String,
    },

    /// Assertion ID was already consumed (replay detected).
    #[error("SAML assertion replay detected for ID '{0}'")]
    AssertionReplayed(String),
}
/// Replay-protection cache for consumed SAML assertion IDs.
pub trait SamlReplayCache: Send + Sync {
    /// Maximum clock skew (in seconds) that validators sharing this cache may configure.
    ///
    /// Why: when multiple validators share one replay cache with different `clock_skew_secs`,
    /// every record must be retained for at least `not_on_or_after + max_clock_skew_secs()` so
    /// a validator with smaller skew cannot cause premature eviction before a validator with
    /// larger skew stops accepting the assertion.
    fn max_clock_skew_secs(&self) -> u64 {
        300
    }

    /// Atomically checks expiry and records `assertion_id` with acceptance deadline `expires_at`
    /// (epoch seconds) at `now_epoch_sec` (epoch seconds).
    ///
    /// Implementations must enforce expiry under the same synchronization and time basis as
    /// pruning: if `now_epoch_sec >= expires_at` (or the cache has already pruned past
    /// `expires_at`), return `Err(SamlError::Expired { .. })` instead of inserting a stale ID.
    /// Returns `Ok(true)` if fresh (newly recorded), or `Ok(false)` if already seen.
    fn record_if_absent(
        &self,
        assertion_id: &str,
        expires_at: u64,
        now_epoch_sec: u64,
    ) -> Result<bool, SamlError>;
}

#[derive(Debug, Default)]
struct ReplayCacheState {
    entries: HashMap<String, u64>,
    /// Secondary expiry index `(expires_at, assertion_id)` so pruning expired entries
    /// is `O(k log N)` for `k` expired entries instead of an `O(N)` full-map scan.
    expiry_index: BTreeSet<(u64, String)>,
    last_pruned_at: u64,
}

impl ReplayCacheState {
    fn prune_up_to(&mut self, cutoff: u64) {
        self.last_pruned_at = self.last_pruned_at.max(cutoff);
        let watermark = self.last_pruned_at;
        while let Some((exp, _)) = self.expiry_index.first() {
            if *exp > watermark {
                break;
            }
            if let Some((exp, id)) = self.expiry_index.pop_first()
                && self.entries.get(&id).copied() == Some(exp)
            {
                self.entries.remove(&id);
            }
        }
    }
}

const DEFAULT_MAX_REPLAY_ENTRIES: usize = 100_000;

/// Thread-safe in-memory [`SamlReplayCache`] suitable for single-instance deployments and tests.
#[derive(Debug)]
pub struct InMemorySamlReplayCache {
    state: Mutex<ReplayCacheState>,
    max_clock_skew_secs: u64,
    max_entries: usize,
}

impl Default for InMemorySamlReplayCache {
    fn default() -> Self {
        Self {
            state: Mutex::new(ReplayCacheState::default()),
            max_clock_skew_secs: 300,
            max_entries: DEFAULT_MAX_REPLAY_ENTRIES,
        }
    }
}

impl InMemorySamlReplayCache {
    /// Creates a new empty replay cache with the default maximum clock skew (300 seconds).
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a new empty replay cache enforcing `max_clock_skew_secs` across all validators
    /// sharing this cache.
    pub fn with_max_clock_skew(max_clock_skew_secs: u64) -> Self {
        Self {
            state: Mutex::new(ReplayCacheState::default()),
            max_clock_skew_secs,
            max_entries: DEFAULT_MAX_REPLAY_ENTRIES,
        }
    }

    /// Configures the maximum number of active assertion IDs retained before failing closed.
    pub fn with_max_entries(mut self, max_entries: usize) -> Self {
        self.max_entries = max_entries.max(1);
        self
    }

    /// Evicts entries whose expiration is `<= now_epoch_sec` and advances the pruning
    /// watermark so concurrent late validations cannot re-insert an already-pruned ID.
    pub fn prune_expired(&self, now_epoch_sec: u64) {
        if let Ok(mut guard) = self.state.lock() {
            guard.prune_up_to(now_epoch_sec);
        }
    }
}

impl SamlReplayCache for InMemorySamlReplayCache {
    fn max_clock_skew_secs(&self) -> u64 {
        self.max_clock_skew_secs
    }

    fn record_if_absent(
        &self,
        assertion_id: &str,
        expires_at: u64,
        now_epoch_sec: u64,
    ) -> Result<bool, SamlError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|e| SamlError::Malformed(format!("replay cache lock poisoned: {e}")))?;
        // Why: enforce the acceptance deadline under the same mutex and monotonic watermark
        // as `prune_expired` so a validation that passed the earlier time check right before
        // expiry cannot race with pruning and re-insert an evicted assertion ID.
        let effective_now = now_epoch_sec.max(guard.last_pruned_at);
        if effective_now >= expires_at {
            return Err(SamlError::Expired {
                not_on_or_after: expires_at,
                current: effective_now,
            });
        }
        // Why: advance `last_pruned_at` to `effective_now` before evicting expired entries so
        // an evicted ID can never be re-accepted by a lagging/concurrent validation with an
        // earlier `now_epoch_sec`, and prune via `expiry_index` in O(k log N) instead of an
        // O(N) scan; fail closed at `max_entries` so unbounded traffic cannot OOM or evict
        // active replay state.
        guard.prune_up_to(effective_now);
        if guard.entries.contains_key(assertion_id) {
            return Ok(false);
        }
        if guard.entries.len() >= self.max_entries {
            return Err(SamlError::Malformed(format!(
                "SAML replay cache capacity ({}) exceeded",
                self.max_entries
            )));
        }
        let id = assertion_id.to_string();
        guard.entries.insert(id.clone(), expires_at);
        guard.expiry_index.insert((expires_at, id));
        Ok(true)
    }
}
/// Whether a response must correlate with an SP-initiated AuthnRequest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SamlFlowMode<'a> {
    /// Solicited response: `InResponseTo` must match the request ID.
    SpInitiated {
        /// AuthnRequest ID the response must answer.
        expected_in_response_to: &'a str,
    },
    /// Unsolicited IdP-initiated response: no correlation ID is expected.
    IdpInitiatedUnsolicited,
}

impl<'a> SamlFlowMode<'a> {
    /// The expected correlation ID, if this is a solicited flow.
    pub fn expected_in_response_to(&self) -> Option<&'a str> {
        match self {
            Self::SpInitiated {
                expected_in_response_to,
            } => Some(expected_in_response_to),
            Self::IdpInitiatedUnsolicited => None,
        }
    }
}

/// Configuration for full SAML 2.0 Web Browser SSO assertion validation.
///
/// The four inputs that make validation meaningful are mandatory: expected
/// audience (SP entity ID), expected issuer (IdP entity ID), expected
/// recipient (ACS URL), and a replay cache. There is deliberately no `Default`.
#[derive(Clone, Copy)]
pub struct SamlValidationConfig<'a> {
    expected_audience: &'a str,
    expected_issuer: &'a str,
    expected_recipient: &'a str,
    expected_destination: Option<&'a str>,
    flow_mode: SamlFlowMode<'a>,
    clock_skew_secs: u64,
    replay_cache: &'a dyn SamlReplayCache,
    require_bearer_confirmation: bool,
}

impl<'a> SamlValidationConfig<'a> {
    /// Creates a config requiring audience, issuer, recipient, and replay protection.
    pub fn new(
        expected_audience: &'a str,
        expected_issuer: &'a str,
        expected_recipient: &'a str,
        replay_cache: &'a dyn SamlReplayCache,
    ) -> Self {
        Self {
            expected_audience,
            expected_issuer,
            expected_recipient,
            expected_destination: None,
            flow_mode: SamlFlowMode::IdpInitiatedUnsolicited,
            clock_skew_secs: 0,
            replay_cache,
            require_bearer_confirmation: true,
        }
    }

    /// Sets the expected `<Response Destination>` URI.
    pub fn with_destination(mut self, destination: &'a str) -> Self {
        self.expected_destination = Some(destination);
        self
    }

    /// Marks the flow as SP-initiated and sets the expected `InResponseTo` ID.
    pub fn with_in_response_to(mut self, id: &'a str) -> Self {
        self.flow_mode = SamlFlowMode::SpInitiated {
            expected_in_response_to: id,
        };
        self
    }

    /// Marks the flow as unsolicited (IdP-initiated).
    pub fn with_idp_initiated_unsolicited(mut self) -> Self {
        self.flow_mode = SamlFlowMode::IdpInitiatedUnsolicited;
        self
    }

    /// Sets the response-correlation flow mode explicitly.
    pub fn with_flow_mode(mut self, mode: SamlFlowMode<'a>) -> Self {
        self.flow_mode = mode;
        self
    }

    /// Sets the allowed clock skew for `NotBefore` / `NotOnOrAfter` checks.
    pub fn with_clock_skew(mut self, secs: u64) -> Self {
        self.clock_skew_secs = secs;
        self
    }

    /// Sets whether at least one valid bearer `<SubjectConfirmation>` is required.
    pub fn with_bearer_confirmation(mut self, require: bool) -> Self {
        self.require_bearer_confirmation = require;
        self
    }

    /// Expected SP audience URI.
    pub fn expected_audience(&self) -> &'a str {
        self.expected_audience
    }

    /// Expected IdP issuer URI.
    pub fn expected_issuer(&self) -> &'a str {
        self.expected_issuer
    }

    /// Expected ACS recipient URI.
    pub fn expected_recipient(&self) -> &'a str {
        self.expected_recipient
    }

    /// Configured replay cache.
    pub fn replay_cache(&self) -> &'a dyn SamlReplayCache {
        self.replay_cache
    }
}

/// Internal check set shared by the strict config and the explicit partial
/// helpers ([`SamlParser::validate`] / [`SamlParser::validate_strict`]).
pub(crate) struct ValidationRequirements<'a> {
    pub(crate) expected_audience: Option<&'a str>,
    pub(crate) expected_issuer: Option<&'a str>,
    pub(crate) expected_destination: Option<&'a str>,
    pub(crate) expected_recipient: Option<&'a str>,
    pub(crate) flow_mode: SamlFlowMode<'a>,
    pub(crate) clock_skew_secs: u64,
    pub(crate) replay_cache: Option<&'a dyn SamlReplayCache>,
    pub(crate) require_bearer_confirmation: bool,
}

impl<'a> ValidationRequirements<'a> {
    fn from_config(config: &SamlValidationConfig<'a>) -> Self {
        Self {
            expected_audience: Some(config.expected_audience),
            expected_issuer: Some(config.expected_issuer),
            expected_destination: config.expected_destination,
            expected_recipient: Some(config.expected_recipient),
            flow_mode: config.flow_mode,
            clock_skew_secs: config.clock_skew_secs,
            replay_cache: Some(config.replay_cache),
            require_bearer_confirmation: config.require_bearer_confirmation,
        }
    }

    #[cfg(test)]
    pub(crate) fn partial() -> Self {
        Self {
            expected_audience: None,
            expected_issuer: None,
            expected_destination: None,
            expected_recipient: None,
            flow_mode: SamlFlowMode::IdpInitiatedUnsolicited,
            clock_skew_secs: 0,
            replay_cache: None,
            require_bearer_confirmation: false,
        }
    }
}

/// Interface for verifying cryptographic signatures on SAML assertions.
pub trait SamlSignatureVerifier: Send + Sync {
    /// Verifies that the specific assertion node is cryptographically valid and covered by signature.
    ///
    /// Ensures that what was cryptographically validated matches the exact assertion node
    /// later consumed by the application shell, closing the trust-boundary gap.
    fn verify_assertion_signature(
        &self,
        raw_xml: &str,
        assertion_id: &str,
        assertion_xml: &str,
    ) -> Result<(), SamlError>;
}

impl SamlParser {
    /// Validates time conditions and audience restrictions against the assertion.
    ///
    /// This performs a partial assertion check (excluding Web Browser SSO bearer
    /// `<SubjectConfirmation>` enforcement). Use [`Self::validate_with_config`] for
    /// full Web Browser SSO profile validation.
    #[cfg(test)]
    pub(crate) fn validate(
        assertion: &SamlAssertion,
        current_epoch_sec: u64,
        expected_audience: Option<&str>,
    ) -> Result<(), SamlError> {
        let requirements = ValidationRequirements {
            expected_audience,
            ..ValidationRequirements::partial()
        };
        Self::validate_requirements(assertion, current_epoch_sec, &requirements)
    }

    /// Strictly validates time conditions, audience, issuer, and destination against the assertion.
    ///
    /// This performs a partial assertion check (excluding Web Browser SSO bearer
    /// `<SubjectConfirmation>` enforcement). Use [`Self::validate_with_config`] for
    /// full Web Browser SSO profile validation.
    #[cfg(test)]
    pub(crate) fn validate_strict(
        assertion: &SamlAssertion,
        current_epoch_sec: u64,
        expected_audience: Option<&str>,
        expected_issuer: Option<&str>,
        expected_destination: Option<&str>,
    ) -> Result<(), SamlError> {
        let requirements = ValidationRequirements {
            expected_audience,
            expected_issuer,
            expected_destination,
            ..ValidationRequirements::partial()
        };
        Self::validate_requirements(assertion, current_epoch_sec, &requirements)
    }

    /// Validates a SAML assertion against the full SAML 2.0 HTTP POST Web Browser SSO profile.
    ///
    /// Requires a [`VerifiedSamlAssertion`] and a [`SamlValidationConfig`] carrying the SP
    /// audience, IdP issuer, ACS recipient, and replay cache, plus a valid
    /// `<AuthnStatement>` with `AuthnInstant` and `<AuthnContext>`.
    pub fn validate_browser_sso(
        assertion: &VerifiedSamlAssertion,
        current_epoch_sec: u64,
        config: &SamlValidationConfig<'_>,
    ) -> Result<(), SamlError> {
        if !assertion.has_authn_statement {
            return Err(SamlError::Malformed(
                "missing required AuthnStatement (with AuthnInstant and AuthnContext) for SAML Web Browser SSO"
                    .into(),
            ));
        }
        // Why: SAML 2.0 HTTP POST Binding §3.5.5.2 requires verifying `<Response Destination="...">`
        // whenever present; default to `expected_recipient` (ACS URL) when `expected_destination`
        // was not explicitly configured (`RC-14`).
        let effective_destination = config.expected_destination.or_else(|| {
            assertion
                .destination
                .as_ref()
                .map(|_| config.expected_recipient)
        });
        let requirements = ValidationRequirements {
            expected_destination: effective_destination,
            require_bearer_confirmation: true,
            ..ValidationRequirements::from_config(config)
        };
        Self::validate_requirements(assertion, current_epoch_sec, &requirements)
    }

    /// Validates configured SAML assertion fields (time conditions with subsecond precision
    /// and clock skew, multi-audience restrictions, optional issuer/destination/recipient/
    /// `InResponseTo`, bearer `SubjectConfirmationData` when `require_bearer_confirmation` is
    /// `true`, and optional replay protection).
    ///
    /// The config always carries audience, issuer, recipient, and a replay cache. This method
    /// does **not** require `<AuthnStatement>`; for full SAML 2.0 HTTP POST Web Browser SSO
    /// enforcement, call [`Self::validate_browser_sso`].
    pub fn validate_with_config(
        assertion: &VerifiedSamlAssertion,
        current_epoch_sec: u64,
        config: &SamlValidationConfig<'_>,
    ) -> Result<(), SamlError> {
        Self::validate_requirements(
            assertion,
            current_epoch_sec,
            &ValidationRequirements::from_config(config),
        )
    }

    pub(crate) fn validate_requirements(
        assertion: &SamlAssertion,
        current_epoch_sec: u64,
        config: &ValidationRequirements<'_>,
    ) -> Result<(), SamlError> {
        let skew = config.clock_skew_secs;

        if let Some(not_before) = assertion.not_before {
            let (nb_secs, nb_nanos) = timestamp_parts(not_before);
            if (current_epoch_sec.saturating_add(skew), 0u32) < (nb_secs, nb_nanos) {
                return Err(SamlError::NotYetValid {
                    not_before: nb_secs,
                    current: current_epoch_sec,
                });
            }
        }

        let not_on_or_after = assertion
            .not_on_or_after
            .ok_or(SamlError::MissingExpirationCondition)?;
        let (noa_secs, noa_nanos) = timestamp_parts(not_on_or_after);

        if (current_epoch_sec, 0u32) >= (noa_secs.saturating_add(skew), noa_nanos) {
            return Err(SamlError::Expired {
                not_on_or_after: noa_secs,
                current: current_epoch_sec,
            });
        }

        if let Some(expected) = config.expected_audience {
            // Why: SAML 2.0 Core §2.5.1.4 requires OR within each `<AudienceRestriction>`
            // and AND across multiple `<AudienceRestriction>` elements.
            let matched = !assertion.audience_restrictions.is_empty()
                && assertion
                    .audience_restrictions
                    .iter()
                    .all(|group| group.iter().any(|a| a == expected));
            if !matched {
                let audiences: Vec<&str> = assertion.audiences().collect();
                let received = if audiences.is_empty() {
                    "<none>".to_string()
                } else {
                    audiences.join(", ")
                };
                return Err(SamlError::AudienceMismatch {
                    expected: expected.to_string(),
                    received,
                });
            }
        }

        if let Some(expected) = config.expected_issuer
            && assertion.issuer != expected
        {
            return Err(SamlError::IssuerMismatch {
                expected: expected.to_string(),
                received: assertion.issuer.clone(),
            });
        }

        if let Some(expected) = config.expected_destination {
            match &assertion.destination {
                Some(received) if received == expected => {}
                Some(received) => {
                    return Err(SamlError::DestinationMismatch {
                        expected: expected.to_string(),
                        received: received.clone(),
                    });
                }
                None => {
                    return Err(SamlError::DestinationMismatch {
                        expected: expected.to_string(),
                        received: "<none>".to_string(),
                    });
                }
            }
        }

        if let Some(expected) = config.flow_mode.expected_in_response_to() {
            // Why: SAML Core requires a solicited `<Response>` envelope to carry the
            // matching `InResponseTo` attribute in addition to the signed bearer
            // `<SubjectConfirmationData/@InResponseTo>` check below.
            if assertion.has_response_envelope {
                match assertion.response_in_response_to.as_deref() {
                    Some(r) if r == expected => {}
                    Some(r) => {
                        return Err(SamlError::InResponseToMismatch {
                            expected: expected.to_string(),
                            received: r.to_string(),
                        });
                    }
                    None => {
                        return Err(SamlError::InResponseToMismatch {
                            expected: expected.to_string(),
                            received: "<none>".to_string(),
                        });
                    }
                }
            } else if let Some(r) = assertion.response_in_response_to.as_deref()
                && r != expected
            {
                return Err(SamlError::InResponseToMismatch {
                    expected: expected.to_string(),
                    received: r.to_string(),
                });
            }
        }

        // Why: Web Browser SSO permits multiple bearer `<SubjectConfirmation>` alternatives
        // and succeeds if at least one confirmation satisfies `NotOnOrAfter` (required on
        // each eligible bearer confirmation), `Recipient`, and `InResponseTo` together.
        // When `expected_in_response_to` is configured, never fall back to the unsigned outer
        // `Response/@InResponseTo` — require correlation from the signed bearer confirmation.
        if !assertion.subject_confirmations.is_empty() {
            let mut last_err: Option<SamlError> = None;
            let mut any_valid = false;
            for scd in &assertion.subject_confirmations {
                let Some(scd_exp) = scd.not_on_or_after else {
                    last_err = Some(SamlError::MissingExpirationCondition);
                    continue;
                };
                let (scd_secs, scd_nanos) = timestamp_parts(scd_exp);
                if (current_epoch_sec, 0u32) >= (scd_secs.saturating_add(skew), scd_nanos) {
                    last_err = Some(SamlError::Expired {
                        not_on_or_after: scd_secs,
                        current: current_epoch_sec,
                    });
                    continue;
                }
                if let Some(expected) = config.expected_recipient {
                    match scd.recipient.as_deref() {
                        Some(r) if r == expected => {}
                        Some(r) => {
                            last_err = Some(SamlError::RecipientMismatch {
                                expected: expected.to_string(),
                                received: r.to_string(),
                            });
                            continue;
                        }
                        None => {
                            last_err = Some(SamlError::RecipientMismatch {
                                expected: expected.to_string(),
                                received: "<none>".to_string(),
                            });
                            continue;
                        }
                    }
                }
                if let Some(expected) = config.flow_mode.expected_in_response_to() {
                    match scd.in_response_to.as_deref() {
                        Some(r) if r == expected => {}
                        Some(r) => {
                            last_err = Some(SamlError::InResponseToMismatch {
                                expected: expected.to_string(),
                                received: r.to_string(),
                            });
                            continue;
                        }
                        None => {
                            last_err = Some(SamlError::InResponseToMismatch {
                                expected: expected.to_string(),
                                received: "<none>".to_string(),
                            });
                            continue;
                        }
                    }
                }
                any_valid = true;
                break;
            }
            if !any_valid {
                return Err(last_err.unwrap_or_else(|| {
                    SamlError::Malformed("no valid bearer SubjectConfirmationData".into())
                }));
            }
        } else {
            if let Some(expected) = config.expected_recipient {
                return Err(SamlError::RecipientMismatch {
                    expected: expected.to_string(),
                    received: "<none>".to_string(),
                });
            }
            if let Some(expected) = config.flow_mode.expected_in_response_to() {
                return Err(SamlError::InResponseToMismatch {
                    expected: expected.to_string(),
                    received: "<none>".to_string(),
                });
            }
            if config.require_bearer_confirmation {
                return Err(SamlError::Malformed(
                    "missing required bearer SubjectConfirmation".into(),
                ));
            }
        }

        if let Some(cache) = config.replay_cache {
            let max_skew = cache.max_clock_skew_secs();
            if skew > max_skew {
                return Err(SamlError::Malformed(format!(
                    "validator clock_skew_secs ({skew}) exceeds replay cache max_clock_skew_secs ({max_skew})"
                )));
            }
            // Why: retain the replay record through the cache's full `max_clock_skew_secs`
            // window (rounding up fractional nanoseconds) and pass `current_epoch_sec` so a
            // validator with smaller skew cannot cause premature eviction before a peer
            // validator with larger skew stops accepting the assertion, and pruning stays
            // atomic with acceptance.
            let replay_expires_at = noa_secs
                .saturating_add(max_skew)
                .saturating_add(u64::from(noa_nanos > 0));
            let fresh =
                cache.record_if_absent(&assertion.id, replay_expires_at, current_epoch_sec)?;
            if !fresh {
                return Err(SamlError::AssertionReplayed(assertion.id.clone()));
            }
        }

        Ok(())
    }

    /// Validates a SAML assertion using an asynchronous replay-protection cache.
    pub async fn validate_with_async_replay(
        assertion: &VerifiedSamlAssertion,
        current_epoch_sec: u64,
        config: &SamlValidationConfig<'_>,
        cache: &dyn AsyncSamlReplayCache,
    ) -> Result<(), SamlError> {
        let sync = ValidationRequirements {
            replay_cache: None,
            ..ValidationRequirements::from_config(config)
        };
        Self::validate_requirements(assertion, current_epoch_sec, &sync)?;

        let not_on_or_after = assertion
            .not_on_or_after
            .ok_or(SamlError::MissingExpirationCondition)?;
        let (noa_secs, noa_nanos) = timestamp_parts(not_on_or_after);
        let max_skew = cache.max_clock_skew_secs();
        if config.clock_skew_secs > max_skew {
            return Err(SamlError::Malformed(format!(
                "validator clock_skew_secs ({}) exceeds replay cache max_clock_skew_secs ({max_skew})",
                config.clock_skew_secs
            )));
        }
        let replay_expires_at = noa_secs
            .saturating_add(max_skew)
            .saturating_add(u64::from(noa_nanos > 0));
        let fresh = cache
            .record_if_absent_async(&assertion.id, replay_expires_at, current_epoch_sec)
            .await?;
        if !fresh {
            return Err(SamlError::AssertionReplayed(assertion.id.clone()));
        }
        Ok(())
    }

    /// Validates a SAML assertion against the full SAML 2.0 HTTP POST Web Browser SSO profile
    /// using an asynchronous replay-protection cache (e.g. [`super::RedisSamlReplayCache`]).
    pub async fn validate_browser_sso_async(
        assertion: &VerifiedSamlAssertion,
        current_epoch_sec: u64,
        config: &SamlValidationConfig<'_>,
        cache: &dyn AsyncSamlReplayCache,
    ) -> Result<(), SamlError> {
        if !assertion.has_authn_statement {
            return Err(SamlError::Malformed(
                "missing required AuthnStatement (with AuthnInstant and AuthnContext) for SAML Web Browser SSO"
                    .into(),
            ));
        }
        // Why: SAML 2.0 HTTP POST Binding §3.5.5.2 requires verifying `<Response Destination="...">`
        // whenever present; default to `expected_recipient` (ACS URL) when `expected_destination`
        // was not explicitly configured (`RC-14`).
        let effective_destination = config.expected_destination.or_else(|| {
            assertion
                .destination
                .as_ref()
                .map(|_| config.expected_recipient)
        });
        let enforced = SamlValidationConfig {
            expected_destination: effective_destination,
            require_bearer_confirmation: true,
            ..*config
        };
        Self::validate_with_async_replay(assertion, current_epoch_sec, &enforced, cache).await
    }
}

fn timestamp_parts(ts: DateTime<Utc>) -> (u64, u32) {
    (ts.timestamp().max(0) as u64, ts.timestamp_subsec_nanos())
}

#[cfg(test)]
mod replay_cache_tests {
    use super::*;

    #[test]
    fn in_memory_replay_cache_prunes_expired_inline_and_enforces_max_entries() {
        let cache = InMemorySamlReplayCache::new().with_max_entries(2);
        assert!(cache.record_if_absent("id-1", 100, 50).unwrap());
        assert!(cache.record_if_absent("id-2", 200, 50).unwrap());

        // At capacity (2 active entries): existing replay still returns Ok(false).
        assert!(!cache.record_if_absent("id-1", 100, 60).unwrap());
        // New unexpired entry fails closed when full.
        assert!(matches!(
            cache.record_if_absent("id-3", 200, 60),
            Err(SamlError::Malformed(ref msg)) if msg.contains("capacity")
        ));

        // Once id-1 expires (now >= 100), inline pruning frees its slot for id-3.
        assert!(cache.record_if_absent("id-3", 250, 100).unwrap());
    }

    #[test]
    fn in_memory_replay_cache_advances_watermark_on_inline_prune() {
        let cache = InMemorySamlReplayCache::new();
        assert!(cache.record_if_absent("id-a", 120, 100).unwrap());
        // Advances time past id-a's expiry (120) and evicts id-a inline.
        assert!(cache.record_if_absent("id-b", 200, 125).unwrap());
        // A lagging/concurrent validation with an earlier `now_epoch_sec` must NOT
        // re-accept the evicted id-a; it must fail closed with Expired.
        assert_eq!(
            cache.record_if_absent("id-a", 120, 115),
            Err(SamlError::Expired {
                not_on_or_after: 120,
                current: 125,
            })
        );
    }
}
