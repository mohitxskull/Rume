#[cfg(test)]
mod saml_parser_and_iso8601_proptests {
    use super::super::*;
    use crate::saml::verify::{SamlFlowMode, ValidationRequirements};
    use proptest::prelude::*;

    proptest! {
        // Security parsers get more than the default 256 cases.
        #![proptest_config(ProptestConfig::with_cases(512))]

        #[test]
        fn parse_unverified_never_panics_on_arbitrary_utf8(xml in "\\PC*") {
            let _ = SamlParser::parse_unverified(&xml);
            let _ = SamlParser::parse_entity_id(&xml);
        }

        #[test]
        fn parse_iso8601_strict_never_panics_on_arbitrary_or_multibyte_offsets(
            s in "\\PC*",
            suffix in "\\PC*",
        ) {
            let _ = parse_iso8601_strict(&s);
            let combined = format!("2026-11-19T12:00:00{suffix}");
            let _ = parse_iso8601_strict(&combined);
        }

        #[test]
        fn parse_iso8601_strict_converts_valid_rfc3339_instants_and_rejects_pre_epoch(
            year in 1970i32..=2099,
            month in 1u32..=12,
            day in 1u32..=31,
            hour in 0u32..=23,
            minute in 0u32..=59,
            second in 0u32..=59,
            use_z in any::<bool>(),
            positive_offset in any::<bool>(),
            off_h in 0u32..=23,
            off_m in 0u32..=59,
        ) {
            // Why full day range: 1..=28 never generated month ends or Feb 29.
            let Some(date) = chrono::NaiveDate::from_ymd_opt(year, month, day) else {
                return Ok(());
            };
            let naive = date
                .and_hms_opt(hour, minute, second)
                .unwrap();

            let (tz_suffix, offset_secs) = if use_z {
                ("Z".to_string(), 0i64)
            } else {
                let sign = if positive_offset { '+' } else { '-' };
                let secs = (off_h as i64) * 3600 + (off_m as i64) * 60;
                let signed = if positive_offset { secs } else { -secs };
                (format!("{sign}{off_h:02}:{off_m:02}"), signed)
            };

            let ts = format!(
                "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}{tz_suffix}"
            );
            let expected_utc = naive.and_utc().timestamp() - offset_secs;

            match expected_utc {
                secs if secs >= 0 => {
                    let parsed = parse_iso8601_strict(&ts)
                        .expect("valid post-epoch RFC 3339 timestamp must succeed");
                    prop_assert_eq!(parsed, secs as u64);
                }
                _ => {
                    let err = parse_iso8601_strict(&ts)
                        .expect_err("pre-1970 UTC instant must fail closed");
                    prop_assert!(matches!(err, SamlError::Malformed(_)));
                }
            }
        }

        #[test]
        fn parse_iso8601_strict_rejects_out_of_range_offsets_space_separator_and_pre_1970(
            bad_hour in 24u32..=99,
            bad_min in 60u32..=99,
            pre_year in 1900i32..=1969,
            sign in prop::sample::select(vec!['+', '-']),
        ) {
            let bad_offset_h = format!("2026-11-19T12:00:00{sign}{bad_hour:02}:00");
            prop_assert!(matches!(
                parse_iso8601_strict(&bad_offset_h),
                Err(SamlError::Malformed(_))
            ));

            let bad_offset_m = format!("2026-11-19T12:00:00{sign}00:{bad_min:02}");
            prop_assert!(matches!(
                parse_iso8601_strict(&bad_offset_m),
                Err(SamlError::Malformed(_))
            ));

            prop_assert!(matches!(
                parse_iso8601_strict("2026-11-19 12:00:00Z"),
                Err(SamlError::Malformed(_))
            ));

            let pre_epoch = format!("{pre_year:04}-06-15T12:00:00Z");
            prop_assert!(matches!(
                parse_iso8601_strict(&pre_epoch),
                Err(SamlError::Malformed(_))
            ));
        }
    }

    #[test]
    fn signed_mode_rejects_reference_outside_signature_signed_info() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct PanicIfCalled(AtomicBool);
        impl SamlSignatureVerifier for PanicIfCalled {
            fn verify_assertion_signature(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<(), SamlError> {
                self.0.store(true, Ordering::SeqCst);
                Ok(())
            }
        }

        // Stray `<ds:Reference URI="#_a1"/>` outside `<ds:Signature><ds:SignedInfo>`.
        let xml = r##"<saml:Assertion xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" xmlns:ds="http://www.w3.org/2000/09/xmldsig#" ID="_a1">
            <saml:Issuer>https://idp.example.com</saml:Issuer>
            <ds:Reference URI="#_a1"/>
            <saml:Subject><saml:NameID>alice@example.org</saml:NameID></saml:Subject>
        </saml:Assertion>"##;

        let verifier = PanicIfCalled(AtomicBool::new(false));
        let err = SamlParser::parse_signed(xml, &verifier)
            .expect_err("stray ds:Reference outside SignedInfo must be rejected");
        assert!(matches!(err, SamlError::SignatureWrappingDetected(_)));
        assert!(
            !verifier.0.load(Ordering::SeqCst),
            "verifier must not be invoked when ds:Reference lacks ds:Signature/ds:SignedInfo ancestry"
        );
    }

    #[test]
    fn claims_assemble_across_cdata_comments_entities_and_nested_issuer() {
        let xml = r#"<saml:Assertion xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_a2">
            <saml:Issuer>https://idp.example.com<saml:Issuer>nested</saml:Issuer>/sso</saml:Issuer>
            <saml:Subject>
                <saml:NameID>alice<![CDATA[@example.org]]></saml:NameID>
            </saml:Subject>
            <saml:Conditions>
                <saml:AudienceRestriction>
                    <saml:Audience>https://sp.example.com/a&amp;b&#63;v=1</saml:Audience>
                </saml:AudienceRestriction>
            </saml:Conditions>
            <saml:AttributeStatement>
                <saml:Attribute Name="roles">
                    <saml:AttributeValue>team <!-- split --> lead &amp; ops</saml:AttributeValue>
                    <saml:AttributeValue>auditor</saml:AttributeValue>
                </saml:Attribute>
            </saml:AttributeStatement>
        </saml:Assertion>"#;

        let assertion = SamlParser::parse_unverified(xml).expect("valid assertion must parse");
        assert_eq!(assertion.issuer, "https://idp.example.com/sso");
        assert_eq!(assertion.subject, "alice@example.org");
        assert_eq!(
            assertion.audiences().collect::<Vec<_>>(),
            vec!["https://sp.example.com/a&b?v=1"]
        );
        assert_eq!(
            assertion.attributes.get("roles"),
            Some(&vec!["team  lead & ops".to_string(), "auditor".to_string()])
        );
    }

    #[test]
    fn unresolved_xml_entity_reference_fails_closed() {
        let xml = r#"<saml:Assertion xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_a3">
            <saml:Issuer>https://idp.example.com</saml:Issuer>
            <saml:Subject><saml:NameID>alice&unknown;example.org</saml:NameID></saml:Subject>
        </saml:Assertion>"#;

        let err = SamlParser::parse_unverified(xml)
            .expect_err("unresolved XML entity reference must fail closed");
        assert!(matches!(err, SamlError::Malformed(_)));
    }

    #[test]
    fn nested_attribute_inside_attribute_value_keeps_owning_attribute_name() {
        let xml = r#"<saml:Assertion xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_a4">
            <saml:Issuer>https://idp.example.com</saml:Issuer>
            <saml:Subject>
                <saml:NameID>alice@example.org</saml:NameID>
            </saml:Subject>
            <saml:AttributeStatement>
                <saml:Attribute Name="roles">
                    <saml:AttributeValue>user<saml:Attribute Name="meta"/></saml:AttributeValue>
                    <saml:AttributeValue>admin</saml:AttributeValue>
                </saml:Attribute>
            </saml:AttributeStatement>
        </saml:Assertion>"#;

        let assertion = SamlParser::parse_unverified(xml).expect("valid assertion must parse");
        assert_eq!(
            assertion.attributes.get("roles"),
            Some(&vec!["user".to_string(), "admin".to_string()]),
            "nested <Attribute> must neither rename nor clear the owning attribute"
        );
        assert!(!assertion.attributes.contains_key("meta"));
    }

    #[test]
    fn signature_subtree_injected_subject_conditions_and_attributes_are_ignored() {
        struct AcceptVerifier;
        impl SamlSignatureVerifier for AcceptVerifier {
            fn verify_assertion_signature(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<(), SamlError> {
                Ok(())
            }
        }

        let xml = r##"<saml:Assertion xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" xmlns:ds="http://www.w3.org/2000/09/xmldsig#" ID="_a_xsw_sig">
            <saml:Issuer>https://idp.example.com</saml:Issuer>
            <ds:Signature>
                <ds:SignedInfo>
                    <ds:Reference URI="#_a_xsw_sig"/>
                </ds:SignedInfo>
                <ds:Object>
                    <saml:Subject>
                        <saml:NameID>alice@acme.example</saml:NameID>
                    </saml:Subject>
                    <saml:Conditions NotBefore="2020-01-01T00:00:00Z" NotOnOrAfter="2099-01-01T00:00:00Z">
                        <saml:AudienceRestriction>
                            <saml:Audience>https://forged-sp.example.com</saml:Audience>
                        </saml:AudienceRestriction>
                    </saml:Conditions>
                    <saml:AttributeStatement>
                        <saml:Attribute Name="roles">
                            <saml:AttributeValue>admin</saml:AttributeValue>
                        </saml:Attribute>
                    </saml:AttributeStatement>
                </ds:Object>
            </ds:Signature>
            <saml:Subject>
                <saml:NameID>mallory@acme.example</saml:NameID>
            </saml:Subject>
            <saml:Conditions NotBefore="2026-11-02T11:00:00Z" NotOnOrAfter="2026-11-02T13:00:00Z">
                <saml:AudienceRestriction>
                    <saml:Audience>https://real-sp.example.com</saml:Audience>
                </saml:AudienceRestriction>
            </saml:Conditions>
            <saml:AttributeStatement>
                <saml:Attribute Name="roles">
                    <saml:AttributeValue>member</saml:AttributeValue>
                </saml:Attribute>
            </saml:AttributeStatement>
        </saml:Assertion>"##;

        let assertion = SamlParser::parse_signed(xml, &AcceptVerifier)
            .expect("valid signed assertion with ds:Object payload must parse real claims");
        assert_eq!(
            assertion.subject, "mallory@acme.example",
            "Subject injected inside ds:Signature/ds:Object must be ignored"
        );
        assert_eq!(
            assertion.audiences().collect::<Vec<_>>(),
            vec!["https://real-sp.example.com"],
            "Audience injected inside ds:Signature/ds:Object must be ignored"
        );
        assert_eq!(
            assertion.attributes.get("roles"),
            Some(&vec!["member".to_string()]),
            "Attribute values injected inside ds:Signature/ds:Object must be ignored"
        );
        assert_eq!(
            assertion.not_before.map(|ts| ts.timestamp() as u64),
            Some(parse_iso8601_strict("2026-11-02T11:00:00Z").unwrap()),
            "NotBefore must come from the outer Conditions, not ds:Signature/ds:Object"
        );
        assert_eq!(
            assertion.not_on_or_after.map(|ts| ts.timestamp() as u64),
            Some(parse_iso8601_strict("2026-11-02T13:00:00Z").unwrap()),
            "NotOnOrAfter must come from the outer Conditions, not ds:Signature/ds:Object"
        );
    }

    #[test]
    fn signed_mode_rejects_unsigned_response_issuer_fallback_when_assertion_lacks_issuer() {
        struct AcceptVerifier;
        impl SamlSignatureVerifier for AcceptVerifier {
            fn verify_assertion_signature(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<(), SamlError> {
                Ok(())
            }
        }

        let xml = r##"<saml2p:Response xmlns:saml2p="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" xmlns:ds="http://www.w3.org/2000/09/xmldsig#" ID="_resp_forged">
            <saml:Issuer>https://attacker-chosen-issuer.example.com</saml:Issuer>
            <saml:Assertion ID="_assert_no_issuer">
                <ds:Signature>
                    <ds:SignedInfo>
                        <ds:Reference URI="#_assert_no_issuer"/>
                    </ds:SignedInfo>
                </ds:Signature>
                <saml:Subject>
                    <saml:NameID>user@enterprise.com</saml:NameID>
                </saml:Subject>
            </saml:Assertion>
        </saml2p:Response>"##;

        let err = SamlParser::parse_signed(xml, &AcceptVerifier)
            .expect_err("signed assertion missing its own <Issuer> must not fall back to unsigned Response <Issuer>");
        assert!(matches!(err, SamlError::Malformed(_)));
    }

    #[test]
    fn advice_extension_audience_cannot_override_assertion_conditions_audience() {
        let xml = r#"<saml:Assertion xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" xmlns:ext="urn:example:ext" ID="_a_adv_aud">
            <saml:Issuer>https://idp.example.com</saml:Issuer>
            <saml:Subject>
                <saml:NameID>alice@acme.example</saml:NameID>
            </saml:Subject>
            <saml:Advice>
                <ext:Payload>
                    <saml:AudienceRestriction>
                        <saml:Audience>https://forged-advice-sp.example.com</saml:Audience>
                    </saml:AudienceRestriction>
                </ext:Payload>
            </saml:Advice>
            <saml:Conditions NotBefore="2026-11-02T11:00:00Z" NotOnOrAfter="2026-11-02T13:00:00Z">
                <saml:AudienceRestriction>
                    <saml:Audience>https://real-sp.example.com</saml:Audience>
                </saml:AudienceRestriction>
            </saml:Conditions>
        </saml:Assertion>"#;

        let assertion = SamlParser::parse_unverified(xml)
            .expect("valid assertion with Advice extension must parse");
        assert_eq!(
            assertion.audiences().collect::<Vec<_>>(),
            vec!["https://real-sp.example.com"],
            "Audience nested under Advice/ext:Payload must not override Assertion/Conditions/AudienceRestriction/Audience"
        );
    }

    #[test]
    fn duplicate_id_attribute_triggers_signature_wrapping_detected() {
        let xml = r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_dup">
            <saml:Assertion ID="_dup">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <saml:Subject><saml:NameID>alice@example.org</saml:NameID></saml:Subject>
            </saml:Assertion>
        </samlp:Response>"#;
        let err = SamlParser::parse_unverified(xml).unwrap_err();
        assert!(matches!(err, SamlError::SignatureWrappingDetected(_)));

        // SAML/XML-DSig implementations disagree on the ID attribute spelling;
        // every accepted spelling must participate in the duplicate check.
        for attr in ["ID", "Id", "id", "AssertionID"] {
            let xml = xml.replace(
                "<saml:Assertion ID=\"_dup\">",
                &format!("<saml:Assertion {attr}=\"_dup\">"),
            );
            let err = match SamlParser::parse_unverified(&xml) {
                Ok(_) => panic!("{attr} duplicate must be rejected"),
                Err(err) => err,
            };
            assert!(
                matches!(err, SamlError::SignatureWrappingDetected(_)),
                "{attr}: {err:?}"
            );
        }
    }

    #[test]
    fn multi_audience_matches_second_entry_and_subject_confirmation_and_replay_cache_work() {
        let xml = r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_r1" Destination="https://sp.example.com/acs" InResponseTo="_req_42">
            <saml:Assertion ID="_a_multi">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <saml:Subject>
                    <saml:NameID>alice@example.org</saml:NameID>
                    <saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer">
                        <saml:SubjectConfirmationData Recipient="https://sp.example.com/acs" NotOnOrAfter="2030-01-01T00:00:00Z" InResponseTo="_req_42"/>
                    </saml:SubjectConfirmation>
                </saml:Subject>
                <saml:Conditions NotBefore="2020-01-01T00:00:00Z" NotOnOrAfter="2030-01-01T00:00:00Z">
                    <saml:AudienceRestriction>
                        <saml:Audience>https://other-sp.example.com</saml:Audience>
                        <saml:Audience>https://sp.example.com</saml:Audience>
                    </saml:AudienceRestriction>
                </saml:Conditions>
            </saml:Assertion>
        </samlp:Response>"#;

        let assertion = SamlParser::parse_unverified(xml).expect("valid assertion");
        assert_eq!(assertion.audiences().count(), 2);

        let now = parse_iso8601_strict("2025-06-01T00:00:00Z").unwrap();
        let replay_cache = InMemorySamlReplayCache::new();
        let cfg = ValidationRequirements {
            expected_audience: Some("https://sp.example.com"),
            expected_issuer: Some("https://idp.example.com"),
            expected_destination: Some("https://sp.example.com/acs"),
            expected_recipient: Some("https://sp.example.com/acs"),
            flow_mode: SamlFlowMode::SpInitiated {
                expected_in_response_to: "_req_42",
            },
            clock_skew_secs: 30,
            replay_cache: Some(&replay_cache),
            ..ValidationRequirements::partial()
        };
        SamlParser::validate_requirements(&assertion, now, &cfg).expect("first use succeeds");

        // Second use of the same assertion ID must fail with AssertionReplayed.
        let replay_err = SamlParser::validate_requirements(&assertion, now, &cfg).unwrap_err();
        assert!(matches!(replay_err, SamlError::AssertionReplayed(_)));

        // Wrong Recipient and wrong InResponseTo fail closed.
        let bad_recipient = SamlParser::validate_requirements(
            &assertion,
            now,
            &ValidationRequirements {
                expected_recipient: Some("https://wrong.example.com/acs"),
                ..ValidationRequirements::partial()
            },
        )
        .unwrap_err();
        assert!(matches!(bad_recipient, SamlError::RecipientMismatch { .. }));

        let bad_irt = SamlParser::validate_requirements(
            &assertion,
            now,
            &ValidationRequirements {
                flow_mode: SamlFlowMode::SpInitiated {
                    expected_in_response_to: "_req_999",
                },
                ..ValidationRequirements::partial()
            },
        )
        .unwrap_err();
        assert!(matches!(bad_irt, SamlError::InResponseToMismatch { .. }));
    }

    #[test]
    fn normalized_attribute_unescapes_recipient_entities() {
        let xml = r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_r_esc">
            <saml:Assertion ID="_a_esc">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <saml:Subject>
                    <saml:NameID>alice@example.org</saml:NameID>
                    <saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer">
                        <saml:SubjectConfirmationData Recipient="https://sp.example/acs?a=1&amp;b=2" NotOnOrAfter="2030-01-01T00:00:00Z"/>
                    </saml:SubjectConfirmation>
                </saml:Subject>
                <saml:Conditions NotBefore="2020-01-01T00:00:00Z" NotOnOrAfter="2030-01-01T00:00:00Z"/>
            </saml:Assertion>
        </samlp:Response>"#;
        let assertion = SamlParser::parse_unverified(xml).expect("valid escaped recipient");
        let now = parse_iso8601_strict("2025-06-01T00:00:00Z").unwrap();
        SamlParser::validate_requirements(
            &assertion,
            now,
            &ValidationRequirements {
                expected_recipient: Some("https://sp.example/acs?a=1&b=2"),
                ..ValidationRequirements::partial()
            },
        )
        .expect("normalized &amp; in Recipient must match unescaped URL");
    }

    #[test]
    fn multiple_bearer_subject_confirmations_succeed_when_first_is_valid_and_second_is_invalid() {
        let xml = r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_r_sc" InResponseTo="_req_ok">
            <saml:Assertion ID="_a_sc">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <saml:Subject>
                    <saml:NameID>alice@example.org</saml:NameID>
                    <saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer">
                        <saml:SubjectConfirmationData Recipient="https://sp.example/acs" NotOnOrAfter="2030-01-01T00:00:00Z" InResponseTo="_req_ok"/>
                    </saml:SubjectConfirmation>
                    <saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer">
                        <saml:SubjectConfirmationData Recipient="https://other-sp.example/acs" NotOnOrAfter="2020-01-01T00:00:00Z" InResponseTo="_req_other"/>
                    </saml:SubjectConfirmation>
                </saml:Subject>
                <saml:Conditions NotBefore="2020-01-01T00:00:00Z" NotOnOrAfter="2030-01-01T00:00:00Z"/>
            </saml:Assertion>
        </samlp:Response>"#;
        let assertion = SamlParser::parse_unverified(xml).expect("valid assertion");
        assert_eq!(assertion.subject_confirmations.len(), 2);
        let now = parse_iso8601_strict("2025-06-01T00:00:00Z").unwrap();
        SamlParser::validate_requirements(
            &assertion,
            now,
            &ValidationRequirements {
                expected_recipient: Some("https://sp.example/acs"),
                flow_mode: SamlFlowMode::SpInitiated {
                    expected_in_response_to: "_req_ok",
                },
                ..ValidationRequirements::partial()
            },
        )
        .expect("valid first bearer SubjectConfirmation must not be overwritten by second");
    }

    #[test]
    fn multiple_audience_restriction_groups_require_and_across_groups() {
        let xml = r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_r_aud">
            <saml:Assertion ID="_a_aud">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <saml:Subject><saml:NameID>alice@example.org</saml:NameID></saml:Subject>
                <saml:Conditions NotBefore="2020-01-01T00:00:00Z" NotOnOrAfter="2030-01-01T00:00:00Z">
                    <saml:AudienceRestriction>
                        <saml:Audience>https://other-sp.example.com</saml:Audience>
                    </saml:AudienceRestriction>
                    <saml:AudienceRestriction>
                        <saml:Audience>https://this-sp.example.com</saml:Audience>
                    </saml:AudienceRestriction>
                </saml:Conditions>
            </saml:Assertion>
        </samlp:Response>"#;
        let assertion = SamlParser::parse_unverified(xml).expect("valid assertion");
        let now = parse_iso8601_strict("2025-06-01T00:00:00Z").unwrap();
        let err = SamlParser::validate_requirements(
            &assertion,
            now,
            &ValidationRequirements {
                expected_audience: Some("https://this-sp.example.com"),
                ..ValidationRequirements::partial()
            },
        )
        .unwrap_err();
        assert!(
            matches!(err, SamlError::AudienceMismatch { .. }),
            "separate <AudienceRestriction> groups require AND semantics"
        );
    }

    #[test]
    fn expected_in_response_to_does_not_fall_back_to_unsigned_response_attribute() {
        let xml = r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_r_irt" InResponseTo="_req_forged">
            <saml:Assertion ID="_a_irt">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <saml:Subject>
                    <saml:NameID>alice@example.org</saml:NameID>
                    <saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer">
                        <saml:SubjectConfirmationData Recipient="https://sp.example/acs" NotOnOrAfter="2030-01-01T00:00:00Z"/>
                    </saml:SubjectConfirmation>
                </saml:Subject>
                <saml:Conditions NotBefore="2020-01-01T00:00:00Z" NotOnOrAfter="2030-01-01T00:00:00Z"/>
            </saml:Assertion>
        </samlp:Response>"#;
        let assertion = SamlParser::parse_unverified(xml).expect("valid assertion");
        let now = parse_iso8601_strict("2025-06-01T00:00:00Z").unwrap();
        let err = SamlParser::validate_requirements(
            &assertion,
            now,
            &ValidationRequirements {
                flow_mode: SamlFlowMode::SpInitiated {
                    expected_in_response_to: "_req_forged",
                },
                ..ValidationRequirements::partial()
            },
        )
        .unwrap_err();
        assert!(
            matches!(err, SamlError::InResponseToMismatch { .. }),
            "must not accept unsigned Response/@InResponseTo when SubjectConfirmationData omits InResponseTo"
        );
    }

    #[test]
    fn replay_cache_retains_entry_through_clock_skew_window() {
        let xml = r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_r_skew">
            <saml:Assertion ID="_a_skew">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <saml:Subject>
                    <saml:NameID>alice@example.org</saml:NameID>
                    <saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer">
                        <saml:SubjectConfirmationData NotOnOrAfter="1970-01-01T00:16:40Z"/>
                    </saml:SubjectConfirmation>
                </saml:Subject>
                <saml:Conditions NotBefore="1970-01-01T00:00:01Z" NotOnOrAfter="1970-01-01T00:16:40Z"/>
            </saml:Assertion>
        </samlp:Response>"#;
        let assertion = SamlParser::parse_unverified(xml).expect("valid assertion");
        assert_eq!(
            assertion.not_on_or_after.map(|ts| ts.timestamp() as u64),
            Some(1000)
        );

        let cache = InMemorySamlReplayCache::new();
        let cfg = ValidationRequirements {
            clock_skew_secs: 30,
            replay_cache: Some(&cache),
            ..ValidationRequirements::partial()
        };
        SamlParser::validate_requirements(&assertion, 999, &cfg).expect("initial validation ok");

        // Prune at exact NotOnOrAfter (1000): the entry must survive through 1000 + 30 = 1030.
        cache.prune_expired(1000);
        let err = SamlParser::validate_requirements(&assertion, 1001, &cfg).unwrap_err();
        assert!(
            matches!(err, SamlError::AssertionReplayed(_)),
            "replay within skew window must still be rejected after pruning at not_on_or_after"
        );
    }

    #[test]
    fn typed_condition_audience_restriction_is_enforced_and_unknown_condition_fails_closed() {
        let xml_excluded = r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" ID="_r_cond">
            <saml:Assertion ID="_a_cond">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <saml:Subject>
                    <saml:NameID>alice@example.org</saml:NameID>
                    <saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer">
                        <saml:SubjectConfirmationData NotOnOrAfter="2030-01-01T00:00:00Z"/>
                    </saml:SubjectConfirmation>
                </saml:Subject>
                <saml:Conditions NotBefore="2020-01-01T00:00:00Z" NotOnOrAfter="2030-01-01T00:00:00Z">
                    <saml:AudienceRestriction>
                        <saml:Audience>https://this-sp.example.com</saml:Audience>
                    </saml:AudienceRestriction>
                    <saml:Condition xsi:type="saml:AudienceRestrictionType">
                        <saml:Audience>https://other-sp.example.com</saml:Audience>
                    </saml:Condition>
                </saml:Conditions>
            </saml:Assertion>
        </samlp:Response>"#;
        let assertion = SamlParser::parse_unverified(xml_excluded).expect("typed condition parses");
        let now = parse_iso8601_strict("2025-06-01T00:00:00Z").unwrap();
        let err = SamlParser::validate_requirements(
            &assertion,
            now,
            &ValidationRequirements {
                expected_audience: Some("https://this-sp.example.com"),
                ..ValidationRequirements::partial()
            },
        )
        .unwrap_err();
        assert!(matches!(err, SamlError::AudienceMismatch { .. }));

        let xml_unknown = r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" ID="_r_unk">
            <saml:Assertion ID="_a_unk">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <saml:Subject><saml:NameID>alice@example.org</saml:NameID></saml:Subject>
                <saml:Conditions NotBefore="2020-01-01T00:00:00Z" NotOnOrAfter="2030-01-01T00:00:00Z">
                    <saml:Condition xmlns:custom="urn:example:custom" xsi:type="custom:CustomConditionType"/>
                </saml:Conditions>
            </saml:Assertion>
        </samlp:Response>"#;
        let err_unknown = SamlParser::parse_unverified(xml_unknown).unwrap_err();
        assert!(matches!(err_unknown, SamlError::Malformed(_)));

        // A foreign namespace prefix bound to `AudienceRestrictionType` must NOT be
        // treated as SAML's built-in AudienceRestrictionType; it must fail closed.
        let xml_foreign_ns = r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" ID="_r_fns">
            <saml:Assertion ID="_a_fns">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <saml:Subject><saml:NameID>alice@example.org</saml:NameID></saml:Subject>
                <saml:Conditions NotBefore="2020-01-01T00:00:00Z" NotOnOrAfter="2030-01-01T00:00:00Z">
                    <saml:Condition xmlns:ext="urn:example:ext" xsi:type="ext:AudienceRestrictionType">
                        <saml:Audience>https://this-sp.example.com</saml:Audience>
                    </saml:Condition>
                </saml:Conditions>
            </saml:Assertion>
        </samlp:Response>"#;
        let err_foreign = SamlParser::parse_unverified(xml_foreign_ns).unwrap_err();
        assert!(matches!(err_foreign, SamlError::Malformed(_)));
    }

    #[test]
    fn subject_confirmation_requires_explicit_bearer_method_and_not_on_or_after_and_outer_in_response_to()
     {
        let now = parse_iso8601_strict("2025-06-01T00:00:00Z").unwrap();
        let requirements = ValidationRequirements {
            require_bearer_confirmation: true,
            ..ValidationRequirements::partial()
        };

        // Missing Method attribute on SubjectConfirmation must NOT be treated as bearer.
        let xml_no_method = r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_r_nm">
            <saml:Assertion ID="_a_nm">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <saml:Subject>
                    <saml:NameID>alice@example.org</saml:NameID>
                    <saml:SubjectConfirmation>
                        <saml:SubjectConfirmationData Recipient="https://sp.example/acs" NotOnOrAfter="2030-01-01T00:00:00Z"/>
                    </saml:SubjectConfirmation>
                </saml:Subject>
                <saml:Conditions NotBefore="2020-01-01T00:00:00Z" NotOnOrAfter="2030-01-01T00:00:00Z"/>
            </saml:Assertion>
        </samlp:Response>"#;
        let a_no_method = SamlParser::parse_unverified(xml_no_method).expect("parses");
        assert!(a_no_method.subject_confirmations.is_empty());
        assert!(matches!(
            SamlParser::validate_requirements(&a_no_method, now, &requirements),
            Err(SamlError::Malformed(_))
        ));

        // Holder-of-key only confirmation must be rejected by default Web Browser SSO validation.
        let xml_hok = r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_r_hok">
            <saml:Assertion ID="_a_hok">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <saml:Subject>
                    <saml:NameID>alice@example.org</saml:NameID>
                    <saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:holder-of-key">
                        <saml:SubjectConfirmationData NotOnOrAfter="2030-01-01T00:00:00Z"/>
                    </saml:SubjectConfirmation>
                </saml:Subject>
                <saml:Conditions NotBefore="2020-01-01T00:00:00Z" NotOnOrAfter="2030-01-01T00:00:00Z"/>
            </saml:Assertion>
        </samlp:Response>"#;
        let a_hok = SamlParser::parse_unverified(xml_hok).expect("parses");
        assert!(matches!(
            SamlParser::validate_requirements(&a_hok, now, &requirements),
            Err(SamlError::Malformed(_))
        ));

        // Bearer confirmation lacking NotOnOrAfter must be rejected; a 2nd valid one can still pass.
        let xml_no_exp = r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_r_ne">
            <saml:Assertion ID="_a_ne">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <saml:Subject>
                    <saml:NameID>alice@example.org</saml:NameID>
                    <saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer">
                        <saml:SubjectConfirmationData Recipient="https://sp.example/acs"/>
                    </saml:SubjectConfirmation>
                </saml:Subject>
                <saml:Conditions NotBefore="2020-01-01T00:00:00Z" NotOnOrAfter="2030-01-01T00:00:00Z"/>
            </saml:Assertion>
        </samlp:Response>"#;
        let a_no_exp = SamlParser::parse_unverified(xml_no_exp).expect("parses");
        assert!(matches!(
            SamlParser::validate_requirements(&a_no_exp, now, &requirements),
            Err(SamlError::MissingExpirationCondition)
        ));

        let xml_second_valid = r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_r_ne2">
            <saml:Assertion ID="_a_ne2">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <saml:Subject>
                    <saml:NameID>alice@example.org</saml:NameID>
                    <saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer">
                        <saml:SubjectConfirmationData Recipient="https://sp.example/acs"/>
                    </saml:SubjectConfirmation>
                    <saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer">
                        <saml:SubjectConfirmationData Recipient="https://sp.example/acs" NotOnOrAfter="2030-01-01T00:00:00Z"/>
                    </saml:SubjectConfirmation>
                </saml:Subject>
                <saml:Conditions NotBefore="2020-01-01T00:00:00Z" NotOnOrAfter="2030-01-01T00:00:00Z"/>
            </saml:Assertion>
        </samlp:Response>"#;
        let a_second_valid = SamlParser::parse_unverified(xml_second_valid).expect("parses");
        SamlParser::validate_requirements(
            &a_second_valid,
            now,
            &ValidationRequirements {
                expected_recipient: Some("https://sp.example/acs"),
                ..ValidationRequirements::partial()},
        )
        .expect("a second valid bearer SubjectConfirmation must succeed when the first lacks NotOnOrAfter");

        // Solicited Response omitting outer Response/@InResponseTo must fail closed even if SCD has it.
        let xml_missing_outer_irt = r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_r_mo">
            <saml:Assertion ID="_a_mo">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <saml:Subject>
                    <saml:NameID>alice@example.org</saml:NameID>
                    <saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer">
                        <saml:SubjectConfirmationData Recipient="https://sp.example/acs" NotOnOrAfter="2030-01-01T00:00:00Z" InResponseTo="_req_ok"/>
                    </saml:SubjectConfirmation>
                </saml:Subject>
                <saml:Conditions NotBefore="2020-01-01T00:00:00Z" NotOnOrAfter="2030-01-01T00:00:00Z"/>
            </saml:Assertion>
        </samlp:Response>"#;
        let a_missing_outer = SamlParser::parse_unverified(xml_missing_outer_irt).expect("parses");
        assert!(matches!(
            SamlParser::validate_requirements(
                &a_missing_outer,
                now,
                &ValidationRequirements {
                    flow_mode: SamlFlowMode::SpInitiated {
                        expected_in_response_to: "_req_ok"
                    },
                    ..ValidationRequirements::partial()
                }
            ),
            Err(SamlError::InResponseToMismatch { .. })
        ));
    }

    #[test]
    fn xsi_type_qname_trims_xml_schema_whitespace_before_namespace_resolution() {
        let xml = r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" ID="_r_qname_ws">
            <saml:Assertion ID="_a_qname_ws">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <saml:Subject>
                    <saml:NameID>alice@example.org</saml:NameID>
                    <saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer">
                        <saml:SubjectConfirmationData Recipient="https://sp.example/acs" NotOnOrAfter="2030-01-01T00:00:00Z"/>
                    </saml:SubjectConfirmation>
                </saml:Subject>
                <saml:Conditions NotBefore="2020-01-01T00:00:00Z" NotOnOrAfter="2030-01-01T00:00:00Z">
                    <saml:Condition xsi:type="  saml:AudienceRestrictionType  ">
                        <saml:Audience>https://sp.example</saml:Audience>
                    </saml:Condition>
                </saml:Conditions>
            </saml:Assertion>
        </samlp:Response>"#;

        let assertion = SamlParser::parse_unverified(xml)
            .expect("whitespace-padded xsi:type QName in SAML namespace must be accepted");
        assert_eq!(
            assertion.audience_restrictions,
            vec![vec!["https://sp.example".to_string()]]
        );
    }

    #[test]
    fn xsi_type_unicode_whitespace_prefix_is_not_trimmed_into_saml_prefix() {
        // U+1680 is a valid XML name character: the prefix `\u{1680}saml` is bound to a foreign
        // namespace and must NOT be collapsed into the SAML-bound `saml` prefix.
        let xml = "<samlp:Response xmlns:samlp=\"urn:oasis:names:tc:SAML:2.0:protocol\" xmlns:saml=\"urn:oasis:names:tc:SAML:2.0:assertion\" xmlns:\u{1680}saml=\"urn:example:foreign\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" ID=\"_r_u1680\">\
            <saml:Assertion ID=\"_a_u1680\">\
                <saml:Issuer>https://idp.example.com</saml:Issuer>\
                <saml:Subject><saml:NameID>alice@example.org</saml:NameID></saml:Subject>\
                <saml:Conditions NotBefore=\"2020-01-01T00:00:00Z\" NotOnOrAfter=\"2030-01-01T00:00:00Z\">\
                    <saml:Condition xsi:type=\"\u{1680}saml:AudienceRestrictionType\">\
                        <saml:Audience>https://sp.example</saml:Audience>\
                    </saml:Condition>\
                </saml:Conditions>\
            </saml:Assertion>\
        </samlp:Response>";

        assert!(
            matches!(
                SamlParser::parse_unverified(xml),
                Err(SamlError::Malformed(_))
            ),
            "foreign-namespace type behind a U+1680 prefix must fail closed"
        );
    }

    #[test]
    fn fractional_second_validity_bounds_are_not_truncated() {
        let xml = r#"<saml:Assertion xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_a_frac">
            <saml:Issuer>https://idp.example.com</saml:Issuer>
            <saml:Subject>
                <saml:NameID>alice@example.org</saml:NameID>
                <saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer">
                    <saml:SubjectConfirmationData Recipient="https://sp.example/acs" NotOnOrAfter="1970-01-01T00:16:40.900Z"/>
                </saml:SubjectConfirmation>
            </saml:Subject>
            <saml:Conditions NotBefore="1970-01-01T00:16:40.900Z" NotOnOrAfter="1970-01-01T00:16:41.900Z"/>
        </saml:Assertion>"#;
        let assertion = SamlParser::parse_unverified(xml).expect("parses fractional seconds");
        // At 1000.000s, NotBefore=1000.900s is still in the future.
        assert!(matches!(
            SamlParser::validate_requirements(&assertion, 1000, &ValidationRequirements::partial()),
            Err(SamlError::NotYetValid { .. })
        ));
        // At 1001.000s, SCD NotOnOrAfter=1000.900s has passed.
        assert!(matches!(
            SamlParser::validate_requirements(&assertion, 1001, &ValidationRequirements::partial()),
            Err(SamlError::Expired { .. })
        ));

        // Conditions NotOnOrAfter=1000.900s must still be valid at 1000.000s (not expired early).
        let xml2 = r#"<saml:Assertion xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_a_frac2">
            <saml:Issuer>https://idp.example.com</saml:Issuer>
            <saml:Subject>
                <saml:NameID>alice@example.org</saml:NameID>
                <saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer">
                    <saml:SubjectConfirmationData Recipient="https://sp.example/acs" NotOnOrAfter="1970-01-01T00:16:40.900Z"/>
                </saml:SubjectConfirmation>
            </saml:Subject>
            <saml:Conditions NotBefore="1970-01-01T00:00:01Z" NotOnOrAfter="1970-01-01T00:16:40.900Z"/>
        </saml:Assertion>"#;
        let assertion2 = SamlParser::parse_unverified(xml2).expect("parses");
        SamlParser::validate_requirements(&assertion2, 1000, &ValidationRequirements::partial())
            .expect("1000.000s is before 1000.900s");
        assert!(matches!(
            SamlParser::validate_requirements(
                &assertion2,
                1001,
                &ValidationRequirements::partial()
            ),
            Err(SamlError::Expired { .. })
        ));
    }

    #[test]
    fn qualified_foreign_attributes_and_nested_response_are_ignored_and_truncated_eof_rejected() {
        // Qualified `ext:Method` must not trigger bearer confirmation.
        let xml_ext_method = r#"<saml:Assertion xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" xmlns:ext="urn:example:ext" ID="_a_ext">
            <saml:Issuer>https://idp.example.com</saml:Issuer>
            <saml:Subject>
                <saml:NameID>alice@example.org</saml:NameID>
                <saml:SubjectConfirmation ext:Method="urn:oasis:names:tc:SAML:2.0:cm:bearer">
                    <saml:SubjectConfirmationData Recipient="https://sp.example/acs" NotOnOrAfter="2030-01-01T00:00:00Z"/>
                </saml:SubjectConfirmation>
            </saml:Subject>
            <saml:Conditions NotBefore="2020-01-01T00:00:00Z" NotOnOrAfter="2030-01-01T00:00:00Z"/>
        </saml:Assertion>"#;
        let a_ext = SamlParser::parse_unverified(xml_ext_method).expect("parses");
        assert!(a_ext.subject_confirmations.is_empty());

        // Nested `<samlp:Response>` inside Advice must not overwrite root Response/@Destination.
        let xml_nested_resp = r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_r_root" Destination="https://sp.example/acs">
            <saml:Assertion ID="_a_nr">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <saml:Subject><saml:NameID>alice@example.org</saml:NameID></saml:Subject>
                <saml:Advice>
                    <samlp:Response ID="_r_nested" Destination="https://evil.example/acs"/>
                </saml:Advice>
            </saml:Assertion>
        </samlp:Response>"#;
        let a_nr = SamlParser::parse_unverified(xml_nested_resp).expect("parses");
        assert_eq!(a_nr.destination.as_deref(), Some("https://sp.example/acs"));

        // Truncated Assertion omitting `</saml:Assertion>` must fail closed at EOF.
        let xml_truncated = r#"<saml:Assertion xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_a_trunc">
            <saml:Issuer>https://idp.example.com</saml:Issuer>
            <saml:Subject><saml:NameID>alice@example.org</saml:NameID></saml:Subject>"#;
        assert!(matches!(
            SamlParser::parse_unverified(xml_truncated),
            Err(SamlError::Malformed(_))
        ));
    }

    #[test]
    fn parse_entity_id_requires_metadata_ns_unqualified_attr_and_decodes_entities() {
        let valid = r#"<md:EntityDescriptor xmlns:md="urn:oasis:names:tc:SAML:2.0:metadata" xmlns:ext="urn:example:ext" ext:entityID="https://wrong.example/" entityID="https://idp.example/?a=1&amp;b=2"/>"#;
        assert_eq!(
            SamlParser::parse_entity_id(valid).expect("valid metadata"),
            "https://idp.example/?a=1&b=2"
        );

        let foreign =
            r#"<EntityDescriptor xmlns="urn:example:foreign" entityID="https://idp.example/"/>"#;
        assert!(matches!(
            SamlParser::parse_entity_id(foreign),
            Err(SamlError::Malformed(_))
        ));
    }

    #[test]
    fn leap_second_timestamps_are_rejected_fail_closed() {
        assert!(matches!(
            parse_iso8601_strict("2016-12-31T23:59:60.500Z"),
            Err(SamlError::Malformed(_))
        ));
    }

    #[test]
    fn validate_browser_sso_enforces_signature_authn_context_audience_recipient_and_shared_skew_replay_cache()
     {
        struct AcceptVerifier;
        impl SamlSignatureVerifier for AcceptVerifier {
            fn verify_assertion_signature(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<(), SamlError> {
                Ok(())
            }
        }

        let cache = InMemorySamlReplayCache::with_max_clock_skew(30);

        // 1. AuthnStatement missing `<AuthnContext>` is rejected (SAML Core §2.7.2).
        let xml_no_context = r##"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" xmlns:ds="http://www.w3.org/2000/09/xmldsig#" ID="_r_sso_nc">
            <saml:Assertion ID="_a_sso_nc">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <ds:Signature><ds:SignedInfo><ds:Reference URI="#_a_sso_nc"/></ds:SignedInfo></ds:Signature>
                <saml:Subject>
                    <saml:NameID>alice@example.org</saml:NameID>
                    <saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer">
                        <saml:SubjectConfirmationData Recipient="https://sp.example/acs" NotOnOrAfter="1970-01-01T00:16:40Z"/>
                    </saml:SubjectConfirmation>
                </saml:Subject>
                <saml:Conditions NotBefore="1970-01-01T00:00:01Z" NotOnOrAfter="1970-01-01T00:16:40Z">
                    <saml:AudienceRestriction><saml:Audience>https://sp.example</saml:Audience></saml:AudienceRestriction>
                </saml:Conditions>
                <saml:AuthnStatement AuthnInstant="1970-01-01T00:00:05Z"/>
            </saml:Assertion>
        </samlp:Response>"##;
        let no_ctx = SamlParser::parse_signed(xml_no_context, &AcceptVerifier).expect("parses");
        assert!(!no_ctx.has_authn_statement);
        let full_cfg = SamlValidationConfig::new(
            "https://sp.example",
            "https://idp.example.com",
            "https://sp.example/acs",
            &cache,
        );
        assert!(matches!(
            SamlParser::validate_browser_sso(&no_ctx, 500, &full_cfg),
            Err(SamlError::Malformed(_))
        ));

        // 1b. Empty `<AuthnContext/>` with no class/decl ref is also rejected (SAML Core §2.7.2.2).
        let xml_empty_context = r##"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" xmlns:ds="http://www.w3.org/2000/09/xmldsig#" ID="_r_sso_ec">
            <saml:Assertion ID="_a_sso_ec">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <ds:Signature><ds:SignedInfo><ds:Reference URI="#_a_sso_ec"/></ds:SignedInfo></ds:Signature>
                <saml:Subject>
                    <saml:NameID>alice@example.org</saml:NameID>
                    <saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer">
                        <saml:SubjectConfirmationData Recipient="https://sp.example/acs" NotOnOrAfter="1970-01-01T00:16:40Z"/>
                    </saml:SubjectConfirmation>
                </saml:Subject>
                <saml:Conditions NotBefore="1970-01-01T00:00:01Z" NotOnOrAfter="1970-01-01T00:16:40Z">
                    <saml:AudienceRestriction><saml:Audience>https://sp.example</saml:Audience></saml:AudienceRestriction>
                </saml:Conditions>
                <saml:AuthnStatement AuthnInstant="1970-01-01T00:00:05Z">
                    <saml:AuthnContext/>
                </saml:AuthnStatement>
            </saml:Assertion>
        </samlp:Response>"##;
        let empty_ctx =
            SamlParser::parse_signed(xml_empty_context, &AcceptVerifier).expect("parses");
        assert!(!empty_ctx.has_authn_statement);
        assert!(matches!(
            SamlParser::validate_browser_sso(&empty_ctx, 500, &full_cfg),
            Err(SamlError::Malformed(_))
        ));

        let xml_full = r##"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" xmlns:ds="http://www.w3.org/2000/09/xmldsig#" ID="_r_sso2">
            <saml:Assertion ID="_a_sso2">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <ds:Signature><ds:SignedInfo><ds:Reference URI="#_a_sso2"/></ds:SignedInfo></ds:Signature>
                <saml:Subject>
                    <saml:NameID>alice@example.org</saml:NameID>
                    <saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer">
                        <saml:SubjectConfirmationData Recipient="https://sp.example/acs" NotOnOrAfter="1970-01-01T00:16:40Z"/>
                    </saml:SubjectConfirmation>
                </saml:Subject>
                <saml:Conditions NotBefore="1970-01-01T00:00:01Z" NotOnOrAfter="1970-01-01T00:16:40Z">
                    <saml:AudienceRestriction><saml:Audience>https://sp.example</saml:Audience></saml:AudienceRestriction>
                </saml:Conditions>
                <saml:AuthnStatement AuthnInstant="1970-01-01T00:00:05Z">
                    <saml:AuthnContext>
                        <saml:AuthnContextClassRef>urn:oasis:names:tc:SAML:2.0:ac:classes:PasswordProtectedTransport</saml:AuthnContextClassRef>
                    </saml:AuthnContext>
                </saml:AuthnStatement>
            </saml:Assertion>
        </samlp:Response>"##;

        let full = SamlParser::parse_signed(xml_full, &AcceptVerifier).expect("parses signed");
        assert!(full.has_authn_statement);

        // 6. Mixed-skew shared replay cache: Validator A (skew 0) validates at 999,
        // `prune_expired(1000)` runs, then Validator B (skew 30) attempts replay at 1001
        // and must still be rejected as `AssertionReplayed`.
        let cfg_skew_0 = SamlValidationConfig::new(
            "https://sp.example",
            "https://idp.example.com",
            "https://sp.example/acs",
            &cache,
        );
        let cfg_skew_30 = cfg_skew_0.with_clock_skew(30);
        SamlParser::validate_browser_sso(&full, 999, &cfg_skew_0).expect("validator A succeeds");
        cache.prune_expired(1000);
        assert!(matches!(
            SamlParser::validate_browser_sso(&full, 1001, &cfg_skew_30),
            Err(SamlError::AssertionReplayed(_))
        ));

        // 7. Validator skew exceeding cache `max_clock_skew_secs` fails closed.
        assert!(matches!(
            SamlParser::validate_browser_sso(&full, 999, &cfg_skew_30.with_clock_skew(60),),
            Err(SamlError::Malformed(_))
        ));

        // 8. Atomic expiry-vs-pruning check: after pruning at 1030, a late validation at 1029
        // must be rejected as Expired instead of re-inserting `_a_sso2`.
        cache.prune_expired(1030);
        assert!(matches!(
            SamlParser::validate_browser_sso(&full, 1029, &cfg_skew_30),
            Err(SamlError::Expired { .. })
        ));
    }

    #[test]
    fn saml_rejects_doctype_and_defaults_response_destination_to_recipient() {
        struct AcceptVerifier;
        impl SamlSignatureVerifier for AcceptVerifier {
            fn verify_assertion_signature(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<(), SamlError> {
                Ok(())
            }
        }

        // 1. DOCTYPE rejected in assertion parser and metadata discovery parser (`RC-14`).
        let assertion_with_doctype = r##"<!DOCTYPE saml:Assertion [<!ENTITY xxe "boom">]>
            <saml:Assertion xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_a_dt">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <saml:Subject><saml:NameID>alice@example.org</saml:NameID></saml:Subject>
                <saml:Conditions NotOnOrAfter="1970-01-01T00:16:40Z"/>
            </saml:Assertion>"##;
        assert!(matches!(
            SamlParser::parse_unverified(assertion_with_doctype),
            Err(SamlError::Malformed(ref msg)) if msg.contains("DOCTYPE")
        ));

        let metadata_with_doctype = r##"<!DOCTYPE EntityDescriptor>
            <md:EntityDescriptor xmlns:md="urn:oasis:names:tc:SAML:2.0:metadata" entityID="https://idp.example.com"/>"##;
        assert!(matches!(
            SamlParser::parse_entity_id(metadata_with_doctype),
            Err(SamlError::Malformed(ref msg)) if msg.contains("DOCTYPE")
        ));

        // 2. When `<Response Destination="...">` is present and `expected_destination` is `None`,
        // `validate_browser_sso` checks `Destination` against `expected_recipient`.
        let xml_mismatched_dest = r##"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" xmlns:ds="http://www.w3.org/2000/09/xmldsig#" ID="_r_dest" Destination="https://other-sp.example/acs">
            <saml:Assertion ID="_a_dest">
                <saml:Issuer>https://idp.example.com</saml:Issuer>
                <ds:Signature><ds:SignedInfo><ds:Reference URI="#_a_dest"/></ds:SignedInfo></ds:Signature>
                <saml:Subject>
                    <saml:NameID>alice@example.org</saml:NameID>
                    <saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer">
                        <saml:SubjectConfirmationData Recipient="https://sp.example/acs" NotOnOrAfter="1970-01-01T00:16:40Z"/>
                    </saml:SubjectConfirmation>
                </saml:Subject>
                <saml:Conditions NotBefore="1970-01-01T00:00:01Z" NotOnOrAfter="1970-01-01T00:16:40Z">
                    <saml:AudienceRestriction><saml:Audience>https://sp.example</saml:Audience></saml:AudienceRestriction>
                </saml:Conditions>
                <saml:AuthnStatement AuthnInstant="1970-01-01T00:00:05Z">
                    <saml:AuthnContext>
                        <saml:AuthnContextClassRef>urn:oasis:names:tc:SAML:2.0:ac:classes:PasswordProtectedTransport</saml:AuthnContextClassRef>
                    </saml:AuthnContext>
                </saml:AuthnStatement>
            </saml:Assertion>
        </samlp:Response>"##;
        let parsed = SamlParser::parse_signed(xml_mismatched_dest, &AcceptVerifier).unwrap();
        let cache = InMemorySamlReplayCache::new();
        let err = SamlParser::validate_browser_sso(
            &parsed,
            500,
            &SamlValidationConfig::new(
                "https://sp.example",
                "https://idp.example.com",
                "https://sp.example/acs",
                &cache,
            ),
        )
        .expect_err("mismatched Response/@Destination must fail when expected_destination is None");
        assert!(
            matches!(err, SamlError::DestinationMismatch { ref expected, ref received }
                if expected == "https://sp.example/acs" && received == "https://other-sp.example/acs"),
            "expected DestinationMismatch, got {err:?}"
        );
    }
}

#[cfg(test)]
mod xmldsig_and_async_replay_tests {
    use super::super::*;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::Arc;

    struct TempKeyDir {
        path: PathBuf,
    }

    impl TempKeyDir {
        fn new(label: &str) -> Self {
            let nonce = rume_foundation::time::now()
                .timestamp_nanos_opt()
                .unwrap_or_default();
            let path = std::env::temp_dir().join(format!(
                "rume-saml-test-{label}-{}-{nonce}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp key dir");
            Self { path }
        }
    }

    impl Drop for TempKeyDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn generate_self_signed_rsa_pem() -> (String, String) {
        let dir = TempKeyDir::new("rsa");
        let key_path = dir.path.join("key.pem");
        let cert_path = dir.path.join("cert.pem");
        let status = Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-subj",
                "/CN=idp.example.test",
                "-days",
                "30",
                "-keyout",
            ])
            .arg(&key_path)
            .arg("-out")
            .arg(&cert_path)
            .output()
            .expect("openssl must run");
        assert!(
            status.status.success(),
            "openssl rsa cert gen failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );
        (
            std::fs::read_to_string(&key_path).expect("read key"),
            std::fs::read_to_string(&cert_path).expect("read cert"),
        )
    }

    fn generate_self_signed_ec_p256_pem() -> (String, String) {
        let dir = TempKeyDir::new("ec256");
        let key_path = dir.path.join("key.pem");
        let cert_path = dir.path.join("cert.pem");
        let status = Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-subj",
                "/CN=idp-ec.example.test",
                "-days",
                "30",
                "-keyout",
            ])
            .arg(&key_path)
            .arg("-out")
            .arg(&cert_path)
            .output()
            .expect("openssl must run");
        assert!(
            status.status.success(),
            "openssl ec cert gen failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );
        (
            std::fs::read_to_string(&key_path).expect("read key"),
            std::fs::read_to_string(&cert_path).expect("read cert"),
        )
    }

    fn run_openssl(args: &[&std::ffi::OsStr]) {
        let output = Command::new("openssl")
            .args(args)
            .output()
            .expect("openssl must run");
        assert!(
            output.status.success(),
            "openssl {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Returns `(ca_cert_pem, leaf_key_pem, leaf_cert_pem)` for a CA-signed IdP leaf.
    fn generate_ca_signed_leaf_rsa_pem(expired: bool) -> (String, String, String) {
        use std::ffi::OsStr;

        let dir = TempKeyDir::new(if expired { "ca-expired" } else { "ca-valid" });
        let ca_key = dir.path.join("ca.key");
        let ca_cert = dir.path.join("ca.pem");
        let leaf_key = dir.path.join("leaf.key");
        let leaf_csr = dir.path.join("leaf.csr");
        let leaf_cert = dir.path.join("leaf.pem");

        run_openssl(&[
            OsStr::new("req"),
            OsStr::new("-x509"),
            OsStr::new("-newkey"),
            OsStr::new("rsa:2048"),
            OsStr::new("-nodes"),
            OsStr::new("-subj"),
            OsStr::new("/CN=Test-Rume-CA"),
            OsStr::new("-days"),
            OsStr::new("30"),
            OsStr::new("-keyout"),
            ca_key.as_os_str(),
            OsStr::new("-out"),
            ca_cert.as_os_str(),
        ]);
        run_openssl(&[
            OsStr::new("req"),
            OsStr::new("-newkey"),
            OsStr::new("rsa:2048"),
            OsStr::new("-nodes"),
            OsStr::new("-subj"),
            OsStr::new("/CN=idp.example.test"),
            OsStr::new("-keyout"),
            leaf_key.as_os_str(),
            OsStr::new("-out"),
            leaf_csr.as_os_str(),
        ]);

        if expired {
            // Why `openssl ca`: it accepts explicit start/end dates on every
            // supported OpenSSL, unlike the newer `x509 -not_after`.
            let index = dir.path.join("index.txt");
            let serial = dir.path.join("serial");
            let newcerts = dir.path.join("newcerts");
            std::fs::create_dir_all(&newcerts).unwrap();
            std::fs::write(&index, "").unwrap();
            std::fs::write(&serial, "1000\n").unwrap();
            let cnf = dir.path.join("ca.cnf");
            // Why: OpenSSL's config parser treats `\` as an escape, so Windows
            // paths must be written with forward slashes.
            let conf_path = |path: &std::path::Path| path.display().to_string().replace('\\', "/");
            std::fs::write(
                &cnf,
                format!(
                    "[ ca ]\ndefault_ca = CA_default\n[ CA_default ]\ndir = {}\ndatabase = {}\nnew_certs_dir = {}\ncertificate = {}\nprivate_key = {}\nserial = {}\ndefault_md = sha256\npolicy = policy_any\n[ policy_any ]\ncommonName = supplied\n",
                    conf_path(&dir.path),
                    conf_path(&index),
                    conf_path(&newcerts),
                    conf_path(&ca_cert),
                    conf_path(&ca_key),
                    conf_path(&serial)
                ),
            )
            .unwrap();
            run_openssl(&[
                OsStr::new("ca"),
                OsStr::new("-batch"),
                OsStr::new("-config"),
                cnf.as_os_str(),
                OsStr::new("-in"),
                leaf_csr.as_os_str(),
                OsStr::new("-out"),
                leaf_cert.as_os_str(),
                OsStr::new("-startdate"),
                OsStr::new("20200101000000Z"),
                OsStr::new("-enddate"),
                OsStr::new("20200102000000Z"),
            ]);
        } else {
            run_openssl(&[
                OsStr::new("x509"),
                OsStr::new("-req"),
                OsStr::new("-in"),
                leaf_csr.as_os_str(),
                OsStr::new("-CA"),
                ca_cert.as_os_str(),
                OsStr::new("-CAkey"),
                ca_key.as_os_str(),
                OsStr::new("-CAcreateserial"),
                OsStr::new("-days"),
                OsStr::new("30"),
                OsStr::new("-out"),
                leaf_cert.as_os_str(),
            ]);
        }

        (
            std::fs::read_to_string(&ca_cert).unwrap(),
            std::fs::read_to_string(&leaf_key).unwrap(),
            std::fs::read_to_string(&leaf_cert).unwrap(),
        )
    }

    fn pem_cert_body(cert_pem: &str) -> String {
        cert_pem
            .lines()
            .filter(|l| !l.starts_with("-----"))
            .collect::<Vec<_>>()
            .join("")
    }

    fn build_signed_saml_response(
        assertion_id: &str,
        subject: &str,
        sig_method_uri: &str,
        key_pem: &str,
        embedded_cert_pem: Option<&str>,
    ) -> String {
        build_signed_saml_response_full(
            assertion_id,
            subject,
            sig_method_uri,
            "http://www.w3.org/2001/04/xmlenc#sha256",
            key_pem,
            embedded_cert_pem,
        )
    }

    fn build_signed_saml_response_full(
        assertion_id: &str,
        subject: &str,
        sig_method_uri: &str,
        digest_method_uri: &str,
        key_pem: &str,
        embedded_cert_pem: Option<&str>,
    ) -> String {
        let key_info = match embedded_cert_pem {
            Some(cert_pem) => format!(
                "<ds:KeyInfo><ds:X509Data><ds:X509Certificate>{}</ds:X509Certificate></ds:X509Data></ds:KeyInfo>",
                pem_cert_body(cert_pem)
            ),
            None => String::new(),
        };

        let template = format!(
            r##"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_resp_1" Version="2.0" IssueInstant="1970-01-01T00:05:00Z" Destination="https://sp.example/acs" InResponseTo="_req_1">
  <saml:Issuer>https://idp.example</saml:Issuer>
  <samlp:Status><samlp:StatusCode Value="urn:oasis:names:tc:SAML:2.0:status:Success"/></samlp:Status>
  <saml:Assertion ID="{assertion_id}" Version="2.0" IssueInstant="1970-01-01T00:05:00Z">
    <saml:Issuer>https://idp.example</saml:Issuer>
    <ds:Signature xmlns:ds="http://www.w3.org/2000/09/xmldsig#">
      <ds:SignedInfo>
        <ds:CanonicalizationMethod Algorithm="http://www.w3.org/2001/10/xml-exc-c14n#"/>
        <ds:SignatureMethod Algorithm="{sig_method_uri}"/>
        <ds:Reference URI="#{assertion_id}">
          <ds:Transforms>
            <ds:Transform Algorithm="http://www.w3.org/2000/09/xmldsig#enveloped-signature"/>
            <ds:Transform Algorithm="http://www.w3.org/2001/10/xml-exc-c14n#"/>
          </ds:Transforms>
          <ds:DigestMethod Algorithm="{digest_method_uri}"/>
          <ds:DigestValue/>
        </ds:Reference>
      </ds:SignedInfo>
      <ds:SignatureValue/>
      {key_info}
    </ds:Signature>
    <saml:Subject>
      <saml:NameID>{subject}</saml:NameID>
      <saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer">
        <saml:SubjectConfirmationData NotOnOrAfter="1970-01-01T00:16:40Z" Recipient="https://sp.example/acs" InResponseTo="_req_1"/>
      </saml:SubjectConfirmation>
    </saml:Subject>
    <saml:Conditions NotBefore="1970-01-01T00:01:40Z" NotOnOrAfter="1970-01-01T00:16:40Z">
      <saml:AudienceRestriction>
        <saml:Audience>https://sp.example</saml:Audience>
      </saml:AudienceRestriction>
    </saml:Conditions>
    <saml:AuthnStatement AuthnInstant="1970-01-01T00:05:00Z">
      <saml:AuthnContext>
        <saml:AuthnContextClassRef>urn:oasis:names:tc:SAML:2.0:ac:classes:PasswordProtectedTransport</saml:AuthnContextClassRef>
      </saml:AuthnContext>
    </saml:AuthnStatement>
    <saml:AttributeStatement>
      <saml:Attribute Name="role">
        <saml:AttributeValue>member</saml:AttributeValue>
      </saml:Attribute>
    </saml:AttributeStatement>
  </saml:Assertion>
</samlp:Response>"##
        );

        let key = bergshamra::keys::loader::load_pem_auto(key_pem.as_bytes(), None)
            .expect("load signing private key");
        let mut km = bergshamra::KeysManager::new();
        km.add_key(key);
        let ctx = bergshamra::DsigContext::new_permissive(km);
        bergshamra::sign(&ctx, &template).expect("bergshamra sign template")
    }

    #[test]
    fn rejects_relative_file_reference_uri_before_verification() {
        let (key_pem, cert_pem) = generate_self_signed_rsa_pem();
        let signed_xml = build_signed_saml_response(
            "_a_rel_1",
            "alice@example.com",
            "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256",
            &key_pem,
            Some(&cert_pem),
        );
        let verifier =
            XmlDsigSamlVerifier::from_pem_cert(&cert_pem).expect("load trusted RSA cert");

        for target in ["Cargo.toml", "definitely-not-a-real-file.txt"] {
            let tampered = signed_xml
                .replace("URI=\"#_a_rel_1\"", &format!("URI=\"{target}\""))
                .replace("ID=\"_a_rel_1\"", &format!("ID=\"{target}\""));

            let parse_err = SamlParser::parse_signed(&tampered, &verifier)
                .expect_err("relative Reference URI must be rejected before verification");
            let direct_err = verifier
                .verify_assertion_signature(&tampered, target, &tampered)
                .expect_err("direct verifier must reject relative Reference URI");

            for err in [parse_err, direct_err] {
                let msg = err.to_string();
                assert!(
                    msg.contains("same-document") || msg.contains("NCName"),
                    "unexpected error for {target}: {msg}"
                );
                assert!(!msg.contains("No such file"), "{msg}");
            }
        }
    }

    #[test]
    fn rejects_xslt_transform_before_verification() {
        let (key_pem, cert_pem) = generate_self_signed_rsa_pem();
        let signed_xml = build_signed_saml_response(
            "_a_xslt_1",
            "alice@example.com",
            "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256",
            &key_pem,
            Some(&cert_pem),
        );
        let verifier =
            XmlDsigSamlVerifier::from_pem_cert(&cert_pem).expect("load trusted RSA cert");
        let tampered = signed_xml.replace(
            "http://www.w3.org/2000/09/xmldsig#enveloped-signature",
            "http://www.w3.org/TR/1999/REC-xslt-19991116",
        );

        let err = verifier
            .verify_assertion_signature(&tampered, "_a_xslt_1", &tampered)
            .expect_err("XSLT transform must be rejected");
        assert!(err.to_string().contains("Transform"), "{err}");
    }

    #[test]
    fn rejects_excessive_signature_elements() {
        let (key_pem, cert_pem) = generate_self_signed_rsa_pem();
        let signed_xml = build_signed_saml_response(
            "_a_many_sigs",
            "alice@example.com",
            "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256",
            &key_pem,
            Some(&cert_pem),
        );
        let verifier =
            XmlDsigSamlVerifier::from_pem_cert(&cert_pem).expect("load trusted RSA cert");
        let extra = "<ds:Signature xmlns:ds=\"http://www.w3.org/2000/09/xmldsig#\"/>".repeat(4);
        let tampered =
            signed_xml.replacen("</saml:Assertion>", &format!("{extra}</saml:Assertion>"), 1);

        let err = verifier
            .verify_assertion_signature(&tampered, "_a_many_sigs", &tampered)
            .expect_err("more than MAX_SIGNATURES must be rejected");
        assert!(err.to_string().contains("too many <ds:Signature>"), "{err}");
    }

    #[test]
    fn rejects_non_ncname_assertion_id() {
        let (key_pem, cert_pem) = generate_self_signed_rsa_pem();
        let signed_xml = build_signed_saml_response(
            "_a_ncname_1",
            "alice@example.com",
            "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256",
            &key_pem,
            Some(&cert_pem),
        );
        let verifier =
            XmlDsigSamlVerifier::from_pem_cert(&cert_pem).expect("load trusted RSA cert");

        for invalid in ["../etc/passwd", "a/b"] {
            let tampered = signed_xml
                .replace("URI=\"#_a_ncname_1\"", &format!("URI=\"#{invalid}\""))
                .replace("ID=\"_a_ncname_1\"", &format!("ID=\"{invalid}\""));
            let err = verifier
                .verify_assertion_signature(&tampered, invalid, &tampered)
                .expect_err("non-NCName Assertion ID must be rejected");
            assert!(
                err.to_string().contains("NCName") || err.to_string().contains("same-document"),
                "{err}"
            );
        }
    }

    #[test]
    fn xmldsig_verifier_accepts_valid_rsa_sha256_enveloped_assertion() {
        let (key_pem, cert_pem) = generate_self_signed_rsa_pem();
        let signed_xml = build_signed_saml_response(
            "_a_rsa_1",
            "alice@example.com",
            "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256",
            &key_pem,
            Some(&cert_pem),
        );
        let verifier =
            XmlDsigSamlVerifier::from_pem_cert(&cert_pem).expect("load trusted RSA cert");
        let assertion =
            SamlParser::parse_signed(&signed_xml, &verifier).expect("RSA-SHA256 assertion valid");
        assert!(assertion.is_signature_verified());
        assert_eq!(assertion.id, "_a_rsa_1");
        assert_eq!(assertion.subject, "alice@example.com");
    }

    #[test]
    fn xmldsig_verifier_accepts_valid_ecdsa_sha256_enveloped_assertion() {
        let (key_pem, cert_pem) = generate_self_signed_ec_p256_pem();
        let signed_xml = build_signed_saml_response(
            "_a_ec_1",
            "bob@example.com",
            "http://www.w3.org/2001/04/xmldsig-more#ecdsa-sha256",
            &key_pem,
            Some(&cert_pem),
        );
        let verifier =
            XmlDsigSamlVerifier::from_pem_cert(&cert_pem).expect("load trusted ECDSA cert");
        let assertion =
            SamlParser::parse_signed(&signed_xml, &verifier).expect("ECDSA-SHA256 assertion valid");
        assert!(assertion.is_signature_verified());
        assert_eq!(assertion.id, "_a_ec_1");
        assert_eq!(assertion.subject, "bob@example.com");
    }

    #[test]
    fn xmldsig_verifier_rejects_tampered_subject_or_attributes() {
        let (key_pem, cert_pem) = generate_self_signed_rsa_pem();
        let signed_xml = build_signed_saml_response(
            "_a_tamper",
            "alice@example.com",
            "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256",
            &key_pem,
            Some(&cert_pem),
        );
        let tampered_xml = signed_xml.replace("alice@example.com", "admin@example.com");
        let verifier =
            XmlDsigSamlVerifier::from_pem_cert(&cert_pem).expect("load trusted RSA cert");
        let err = SamlParser::parse_signed(&tampered_xml, &verifier)
            .expect_err("tampered subject must fail verification");
        assert!(
            matches!(err, SamlError::InvalidSignature(_)),
            "expected InvalidSignature, got {err:?}"
        );
    }

    #[test]
    fn xmldsig_verifier_rejects_untrusted_embedded_certificate() {
        let (_trusted_key_pem, trusted_cert_pem) = generate_self_signed_rsa_pem();
        let (attacker_key_pem, attacker_cert_pem) = generate_self_signed_rsa_pem();
        let attacker_signed_xml = build_signed_saml_response(
            "_a_evil_cert",
            "attacker@example.com",
            "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256",
            &attacker_key_pem,
            Some(&attacker_cert_pem),
        );
        let verifier =
            XmlDsigSamlVerifier::from_pem_cert(&trusted_cert_pem).expect("load trusted RSA cert");
        let err = SamlParser::parse_signed(&attacker_signed_xml, &verifier)
            .expect_err("untrusted embedded cert must be rejected");
        assert!(
            matches!(err, SamlError::InvalidSignature(_)),
            "expected InvalidSignature, got {err:?}"
        );
    }

    #[test]
    fn xmldsig_verifier_rejects_sha1_signature_or_digest_algorithm() {
        let (key_pem, cert_pem) = generate_self_signed_rsa_pem();
        let verifier =
            XmlDsigSamlVerifier::from_pem_cert(&cert_pem).expect("load trusted RSA cert");

        // Why genuinely sign with SHA-1: mutating the algorithm URI of an
        // already-signed document makes bergshamra reject the signature, so
        // the allowlist was never exercised (a `validate_signature_algorithms`
        // returning Ok(()) passed the old test).
        let cases = [
            (
                "SignatureMethod",
                "http://www.w3.org/2000/09/xmldsig#rsa-sha1",
                "http://www.w3.org/2001/04/xmlenc#sha256",
            ),
            (
                "DigestMethod",
                "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256",
                "http://www.w3.org/2000/09/xmldsig#sha1",
            ),
        ];
        for (label, sig, digest) in cases {
            let signed_xml = build_signed_saml_response_full(
                "_a_sha1",
                "alice@example.com",
                sig,
                digest,
                &key_pem,
                None,
            );
            let err = SamlParser::parse_signed(&signed_xml, &verifier)
                .expect_err("SHA-1 must be rejected");
            assert!(
                matches!(err, SamlError::InvalidSignature(ref m) if m.contains("unsupported or disallowed")),
                "{label}: expected the allowlist to reject it, got {err:?}"
            );
        }
    }

    #[test]
    fn xmldsig_verifier_rejects_xsw_signed_decoy_assertion_wrapping_attack() {
        let (key_pem, cert_pem) = generate_self_signed_rsa_pem();
        let decoy_signed_resp = build_signed_saml_response(
            "_decoy_signed",
            "legit@example.com",
            "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256",
            &key_pem,
            None,
        );
        // Extract the signed `<saml:Assertion ...>...</saml:Assertion>` block and wrap it
        // after an unsigned `<saml:Assertion ID="_evil_unsigned">` so `SamlParser` extracts
        // `_evil_unsigned` while a valid signature for `_decoy_signed` sits in the document.
        let start = decoy_signed_resp
            .find("<saml:Assertion ")
            .expect("decoy assertion start");
        let end = decoy_signed_resp
            .rfind("</saml:Assertion>")
            .expect("decoy assertion end")
            + "</saml:Assertion>".len();
        let signed_decoy_assertion = &decoy_signed_resp[start..end];

        let xsw_xml = format!(
            r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_resp_xsw" Version="2.0" IssueInstant="1970-01-01T00:05:00Z">
  <saml:Issuer>https://idp.example</saml:Issuer>
  <saml:Assertion ID="_evil_unsigned" Version="2.0" IssueInstant="1970-01-01T00:05:00Z">
    <saml:Issuer>https://idp.example</saml:Issuer>
    <saml:Subject><saml:NameID>admin@example.com</saml:NameID></saml:Subject>
    <saml:Conditions NotBefore="1970-01-01T00:01:40Z" NotOnOrAfter="1970-01-01T00:16:40Z"/>
  </saml:Assertion>
  <samlp:Extensions>{signed_decoy_assertion}</samlp:Extensions>
</samlp:Response>"#
        );

        let verifier =
            XmlDsigSamlVerifier::from_pem_cert(&cert_pem).expect("load trusted RSA cert");
        let err = SamlParser::parse_signed(&xsw_xml, &verifier)
            .expect_err("XSW wrapped decoy assertion must be rejected");
        assert!(
            matches!(err, SamlError::SignatureWrappingDetected(_)),
            "expected SignatureWrappingDetected, got {err:?}"
        );

        // Also reject duplicate ID attributes across the document.
        let dup_id_xml = decoy_signed_resp.replacen(
            "<saml:Issuer>https://idp.example</saml:Issuer>",
            "<saml:Issuer ID=\"_decoy_signed\">https://idp.example</saml:Issuer>",
            1,
        );
        let dup_err = SamlParser::parse_signed(&dup_id_xml, &verifier)
            .expect_err("duplicate ID attribute must be rejected");
        assert!(
            matches!(dup_err, SamlError::SignatureWrappingDetected(_)),
            "expected SignatureWrappingDetected for duplicate ID, got {dup_err:?}"
        );
    }

    #[test]
    fn xmldsig_verifier_rejects_xsw1_through_xsw8() {
        let (key_pem, cert_pem) = generate_self_signed_rsa_pem();
        let signed = build_signed_saml_response(
            "_legit_signed",
            "legit@example.com",
            "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256",
            &key_pem,
            Some(&cert_pem),
        );
        let start = signed.find("<saml:Assertion ").expect("assertion start");
        let end =
            signed.rfind("</saml:Assertion>").expect("assertion end") + "</saml:Assertion>".len();
        let signed_assertion = &signed[start..end];

        let evil = r#"<saml:Assertion ID="_evil_unsigned" Version="2.0" IssueInstant="1970-01-01T00:05:00Z"><saml:Issuer>https://idp.example</saml:Issuer><saml:Subject><saml:NameID>admin@example.com</saml:NameID></saml:Subject><saml:Conditions NotOnOrAfter="1970-01-01T00:16:40Z"/></saml:Assertion>"#;
        let wrap = |body: &str| {
            format!(
                r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" xmlns:ds="http://www.w3.org/2000/09/xmldsig#" ID="_resp_xsw" Version="2.0" IssueInstant="1970-01-01T00:05:00Z"><samlp:Status><samlp:StatusCode Value="urn:oasis:names:tc:SAML:2.0:status:Success"/></samlp:Status>{body}</samlp:Response>"#
            )
        };

        let variants = [
            (
                "XSW1 signed-after-evil",
                wrap(&format!("{evil}{signed_assertion}")),
            ),
            (
                "XSW2 signed-before-evil",
                wrap(&format!("{signed_assertion}{evil}")),
            ),
            (
                "XSW3 evil-wraps-signed",
                wrap(&format!(
                    r#"<saml:Assertion ID="_evil_parent">{signed_assertion}</saml:Assertion>"#
                )),
            ),
            (
                "XSW4 signed-in-extensions",
                wrap(&format!(
                    r#"<samlp:Extensions>{signed_assertion}</samlp:Extensions>{evil}"#
                )),
            ),
            (
                "XSW5 evil-then-signed-in-advice",
                wrap(&format!(
                    r#"{evil}<saml:Advice>{signed_assertion}</saml:Advice>"#
                )),
            ),
            (
                "XSW6 signed-in-evil-subject",
                wrap(&format!(
                    r#"<saml:Assertion ID="_evil_subject"><saml:Subject><saml:NameID>admin@example.com</saml:NameID></saml:Subject>{signed_assertion}</saml:Assertion>"#
                )),
            ),
            (
                "XSW7 signed-in-ds-object",
                wrap(&format!(
                    r#"<saml:Assertion ID="_evil_object"><ds:Object>{signed_assertion}</ds:Object></saml:Assertion>"#
                )),
            ),
            (
                "XSW8 duplicate-signed-id",
                wrap(&signed_assertion.replacen("ID=\"_legit_signed\"", "ID=\"_resp_xsw\"", 1)),
            ),
        ];

        let verifier =
            XmlDsigSamlVerifier::from_pem_cert(&cert_pem).expect("load trusted RSA cert");
        for (label, xml) in variants {
            let err = SamlParser::parse_signed(&xml, &verifier)
                .expect_err(&format!("{label} must be rejected"));
            assert!(
                matches!(err, SamlError::SignatureWrappingDetected(_)),
                "{label}: expected SignatureWrappingDetected, got {err:?}"
            );
        }
    }

    #[test]
    fn xmldsig_verifier_rejects_non_success_response_status() {
        let (key_pem, cert_pem) = generate_self_signed_rsa_pem();
        let signed = build_signed_saml_response(
            "_a_status",
            "alice@example.com",
            "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256",
            &key_pem,
            Some(&cert_pem),
        );
        let failed = signed.replace(
            "urn:oasis:names:tc:SAML:2.0:status:Success",
            "urn:oasis:names:tc:SAML:2.0:status:Requester",
        );
        let verifier =
            XmlDsigSamlVerifier::from_pem_cert(&cert_pem).expect("load trusted RSA cert");
        let err = SamlParser::parse_signed(&failed, &verifier)
            .expect_err("non-Success StatusCode must be rejected");
        assert!(
            matches!(err, SamlError::Malformed(ref m) if m.contains("StatusCode")),
            "{err:?}"
        );
    }

    #[test]
    fn xmldsig_verifier_accepts_ca_signed_leaf_and_rejects_expired_leaf() {
        let (ca_pem, leaf_key_pem, leaf_cert_pem) = generate_ca_signed_leaf_rsa_pem(false);
        let chain = format!("{}\n{}", leaf_cert_pem.trim_end(), ca_pem);
        let signed = build_signed_saml_response(
            "_a_ca",
            "alice@example.com",
            "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256",
            &leaf_key_pem,
            Some(&leaf_cert_pem),
        );
        let verifier = XmlDsigSamlVerifier::from_pem_certs(&[&chain])
            .expect("load CA and leaf certificate chain");
        let assertion = SamlParser::parse_signed(&signed, &verifier)
            .expect("a CA-signed IdP leaf must verify through its root");
        assert_eq!(assertion.id, "_a_ca");

        let (ca_pem, leaf_key_pem, leaf_cert_pem) = generate_ca_signed_leaf_rsa_pem(true);
        let chain = format!("{}\n{}", leaf_cert_pem.trim_end(), ca_pem);
        let signed = build_signed_saml_response(
            "_a_ca_expired",
            "alice@example.com",
            "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256",
            &leaf_key_pem,
            Some(&leaf_cert_pem),
        );
        let verifier =
            XmlDsigSamlVerifier::from_pem_certs(&[&chain]).expect("load expired CA chain");
        let err = SamlParser::parse_signed(&signed, &verifier)
            .expect_err("an expired leaf certificate must be rejected");
        assert!(matches!(err, SamlError::InvalidSignature(_)), "{err:?}");
    }

    #[test]
    fn saml_parser_rejects_oversized_deeply_nested_and_attribute_heavy_xml() {
        let oversized = format!("<root>{}</root>", "a".repeat(MAX_SAML_XML_BYTES));
        assert!(matches!(
            SamlParser::parse_unverified(&oversized),
            Err(SamlError::Malformed(_))
        ));

        let deep = format!("{}{}", "<a>".repeat(65), "</a>".repeat(65));
        assert!(matches!(
            SamlParser::parse_unverified(&deep),
            Err(SamlError::Malformed(_))
        ));

        let attrs = (0..65)
            .map(|i| format!("a{i}=\"v\""))
            .collect::<Vec<_>>()
            .join(" ");
        let heavy = format!("<a {attrs}/>");
        assert!(matches!(
            SamlParser::parse_unverified(&heavy),
            Err(SamlError::Malformed(_))
        ));
    }

    #[tokio::test]
    async fn validate_browser_sso_async_enforces_replay_and_clock_skew_via_async_cache() {
        let (key_pem, cert_pem) = generate_self_signed_rsa_pem();
        let signed_xml = build_signed_saml_response(
            "_a_async_sso",
            "alice@example.com",
            "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256",
            &key_pem,
            None,
        );
        let verifier =
            XmlDsigSamlVerifier::from_pem_cert(&cert_pem).expect("load trusted RSA cert");
        let assertion = SamlParser::parse_signed(&signed_xml, &verifier).expect("signed assertion");

        let sync_cache = Arc::new(InMemorySamlReplayCache::with_max_clock_skew(30));
        let config_cache = Arc::clone(&sync_cache);
        let async_cache = SyncReplayCacheAdapter::new(sync_cache);

        let cfg = SamlValidationConfig::new(
            "https://sp.example",
            "https://idp.example",
            "https://sp.example/acs",
            config_cache.as_ref(),
        )
        .with_destination("https://sp.example/acs")
        .with_in_response_to("_req_1")
        .with_clock_skew(10);

        SamlParser::validate_browser_sso_async(&assertion, 500, &cfg, &async_cache)
            .await
            .expect("first async browser SSO validation succeeds");

        // Replay must be rejected.
        let replay_err =
            SamlParser::validate_browser_sso_async(&assertion, 501, &cfg, &async_cache)
                .await
                .expect_err("replayed assertion must be rejected");
        assert!(matches!(replay_err, SamlError::AssertionReplayed(ref id) if id == "_a_async_sso"));

        // Validator skew exceeding cache max_clock_skew_secs must fail closed.
        let excessive_skew_cfg = cfg.with_clock_skew(60);
        let skew_err = SamlParser::validate_browser_sso_async(
            &assertion,
            502,
            &excessive_skew_cfg,
            &async_cache,
        )
        .await
        .expect_err("excessive clock skew must fail closed");
        assert!(matches!(skew_err, SamlError::Malformed(_)));

        // XmlDsigSamlVerifier must reject DOCTYPE directly even if called outside SamlParser.
        let doctype_xml = format!("<!DOCTYPE samlp:Response>{signed_xml}");
        let doctype_err = verifier
            .verify_assertion_signature(&doctype_xml, "_a_async_sso", &doctype_xml)
            .expect_err("XmlDsigSamlVerifier must reject DOCTYPE");
        assert!(matches!(
            doctype_err,
            SamlError::Malformed(ref msg) if msg.contains("DOCTYPE")
        ));
    }

    #[cfg(feature = "redis")]
    #[tokio::test]
    async fn redis_saml_replay_cache_key_formatting_and_expired_assertion_rejection() {
        let pool = rume_data::redis::RedisPool::from_url("redis://127.0.0.1:6399")
            .expect("create redis pool");
        let default_cache = RedisSamlReplayCache::new(pool.clone());
        assert_eq!(default_cache.format_key("_a1"), "rume:saml:replay:_a1");
        assert_eq!(default_cache.max_clock_skew_secs(), 300);

        let custom_cache = RedisSamlReplayCache::new(pool.clone())
            .try_with_prefix("custom:saml:")
            .expect("valid prefix")
            .with_max_clock_skew_secs(120);
        assert_eq!(custom_cache.format_key("_a1"), "custom:saml:_a1");
        assert_eq!(custom_cache.max_clock_skew_secs(), 120);

        for bad in ["", ":", "a{b", "a}b", "{}"] {
            assert!(
                RedisSamlReplayCache::new(pool.clone())
                    .try_with_prefix(bad)
                    .is_err(),
                "prefix {bad:?} must be rejected"
            );
        }

        // Expired assertion (now >= expires_at) must return Expired before touching Redis.
        let eq_err = custom_cache
            .record_if_absent_async("_a1", 1000, 1000)
            .await
            .expect_err("now == expires_at must be rejected");
        assert!(matches!(
            eq_err,
            SamlError::Expired {
                not_on_or_after: 1000,
                current: 1000
            }
        ));

        let past_err = custom_cache
            .record_if_absent_async("_a1", 1000, 1005)
            .await
            .expect_err("now > expires_at must be rejected");
        assert!(matches!(
            past_err,
            SamlError::Expired {
                not_on_or_after: 1000,
                current: 1005
            }
        ));

        // Unreachable Redis must fail closed with an opaque store-unavailable error,
        // never silently returning Ok(true) or leaking the raw Redis error.
        let infra_err = custom_cache
            .record_if_absent_async("_a1", 2000, 1000)
            .await
            .expect_err("unreachable Redis must fail closed");
        assert!(matches!(infra_err, SamlError::ReplayStoreUnavailable));
    }
}

#[cfg(test)]
mod facade_parity_tests {
    use super::super::*;

    #[test]
    fn test_saml_assertion_parsing_and_validation() {
        let saml_xml = r#"
<saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_abc123" IssueInstant="2026-11-02T12:00:00Z">
    <saml2:Issuer>https://idp.enterprise.com/saml</saml2:Issuer>
    <saml2:Subject>
        <saml2:NameID Format="urn:oasis:names:tc:SAML:1.1:nameid-format:emailAddress">bob@enterprise.com</saml2:NameID>
    </saml2:Subject>
    <saml2:Conditions NotOnOrAfter="2026-11-02T13:00:00Z">
        <saml2:AudienceRestriction>
            <saml2:Audience>https://sp.myapp.io/saml/metadata</saml2:Audience>
        </saml2:AudienceRestriction>
    </saml2:Conditions>
    <saml2:AttributeStatement>
        <saml2:Attribute Name="department">
            <saml2:AttributeValue>Engineering</saml2:AttributeValue>
        </saml2:Attribute>
        <saml2:Attribute Name="roles">
            <saml2:AttributeValue>Developer</saml2:AttributeValue>
            <saml2:AttributeValue>DevOps</saml2:AttributeValue>
        </saml2:Attribute>
    </saml2:AttributeStatement>
</saml2:Assertion>
"#;

        let assertion = SamlParser::parse_unverified(saml_xml).unwrap();
        assert_eq!(assertion.id, "_abc123");
        assert_eq!(assertion.issuer, "https://idp.enterprise.com/saml");
        assert_eq!(assertion.subject, "bob@enterprise.com");
        assert_eq!(
            assertion.audiences().collect::<Vec<_>>(),
            vec!["https://sp.myapp.io/saml/metadata"]
        );

        let dept = assertion.attributes.get("department").unwrap();
        assert_eq!(dept, &vec!["Engineering".to_string()]);

        let roles = assertion.attributes.get("roles").unwrap();
        assert_eq!(roles, &vec!["Developer".to_string(), "DevOps".to_string()]);

        // Validation pass
        let valid = SamlParser::validate(
            &assertion,
            1700000000,
            Some("https://sp.myapp.io/saml/metadata"),
        );
        assert!(valid.is_ok());

        // Audience mismatch rejection
        let mismatch = SamlParser::validate(&assertion, 1700000000, Some("https://other-sp.com"));
        assert!(matches!(mismatch, Err(SamlError::AudienceMismatch { .. })));
    }

    #[test]
    fn test_saml_condition_timestamps_and_comment_injection() {
        let saml_xml = r#"
<saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_time123">
    <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
    <!-- Injected comment trying to spoof NameID:
    <saml2:NameID>ceo@enterprise.com</saml2:NameID>
    -->
    <saml2:Subject>
        <saml2:NameID>contractor@enterprise.com</saml2:NameID>
    </saml2:Subject>
    <saml2:Conditions NotBefore="2026-11-02T10:00:00Z" NotOnOrAfter="2026-11-02T14:00:00Z">
        <saml2:Audience>https://sp.myapp.io</saml2:Audience>
    </saml2:Conditions>
</saml2:Assertion>
"#;

        let assertion = SamlParser::parse_unverified(saml_xml).unwrap();
        // Comment was stripped, subject is contractor, not ceo
        assert_eq!(assertion.subject, "contractor@enterprise.com");
        assert!(assertion.not_before.is_some());
        assert!(assertion.not_on_or_after.is_some());

        let nb = assertion.not_before.unwrap().timestamp() as u64;
        let noa = assertion.not_on_or_after.unwrap().timestamp() as u64;
        assert!(nb < noa);

        // Before NotBefore: returns NotYetValid
        let res = SamlParser::validate(&assertion, nb - 100, Some("https://sp.myapp.io"));
        assert!(matches!(res, Err(SamlError::NotYetValid { .. })));

        // After NotOnOrAfter: returns Expired
        let res = SamlParser::validate(&assertion, noa + 100, Some("https://sp.myapp.io"));
        assert!(matches!(res, Err(SamlError::Expired { .. })));

        // Within window: returns Ok
        let res = SamlParser::validate(&assertion, nb + 100, Some("https://sp.myapp.io"));
        assert!(res.is_ok());
    }

    #[test]
    fn test_saml_signature_verifier() {
        struct MockVerifier {
            should_pass: bool,
        }

        impl SamlSignatureVerifier for MockVerifier {
            fn verify_assertion_signature(
                &self,
                _raw_xml: &str,
                _assertion_id: &str,
                _assertion_xml: &str,
            ) -> Result<(), SamlError> {
                if self.should_pass {
                    Ok(())
                } else {
                    Err(SamlError::InvalidSignature("bad digest".into()))
                }
            }
        }

        let saml_xml = r##"
<saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_sig123">
    <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
    <ds:Signature xmlns:ds="http://www.w3.org/2000/09/xmldsig#">
        <ds:SignedInfo>
            <ds:Reference URI="#_sig123" />
        </ds:SignedInfo>
    </ds:Signature>
    <saml2:Subject><saml2:NameID>user@test.org</saml2:NameID></saml2:Subject>
</saml2:Assertion>
"##;

        let valid_verifier = MockVerifier { should_pass: true };
        let res = SamlParser::parse_with_verifier(saml_xml, Some(&valid_verifier));
        assert!(res.is_ok());

        let invalid_verifier = MockVerifier { should_pass: false };
        let res = SamlParser::parse_with_verifier(saml_xml, Some(&invalid_verifier));
        assert!(matches!(res, Err(SamlError::InvalidSignature(_))));

        // parse_signed convenience
        let signed_res = SamlParser::parse_signed(saml_xml, &valid_verifier);
        assert!(signed_res.is_ok());
    }

    #[test]
    fn test_saml_signature_wrapping_and_strict_validation() {
        // 1. Detect Signature Wrapping Attack: multiple assertions
        let xsw_xml = r#"
<saml2p:Response xmlns:saml2p="urn:oasis:names:tc:SAML:2.0:protocol" Destination="https://sp.myapp.io/saml/acs">
    <saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_legit">
        <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
        <saml2:Subject><saml2:NameID>legit@enterprise.com</saml2:NameID></saml2:Subject>
    </saml2:Assertion>
    <saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_forged">
        <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
        <saml2:Subject><saml2:NameID>attacker@enterprise.com</saml2:NameID></saml2:Subject>
    </saml2:Assertion>
</saml2p:Response>
"#;

        let res = SamlParser::parse_unverified(xsw_xml);
        assert!(matches!(res, Err(SamlError::SignatureWrappingDetected(_))));

        // 2. Detect Reference URI mismatch
        let ref_mismatch_xml = r##"
<saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_actual123">
    <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
    <saml2:Subject><saml2:NameID>legit@enterprise.com</saml2:NameID></saml2:Subject>
    <ds:Signature xmlns:ds="http://www.w3.org/2000/09/xmldsig#">
        <ds:SignedInfo>
            <ds:Reference URI="#_differentId" />
        </ds:SignedInfo>
    </ds:Signature>
</saml2:Assertion>
"##;

        let res_ref = SamlParser::parse_unverified(ref_mismatch_xml);
        assert!(matches!(
            res_ref,
            Err(SamlError::SignatureWrappingDetected(_))
        ));

        // 3. Strict validation: checks issuer and destination
        let valid_xml = r#"
<saml2p:Response xmlns:saml2p="urn:oasis:names:tc:SAML:2.0:protocol" Destination="https://sp.myapp.io/saml/acs">
    <saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_single123">
        <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
        <saml2:Subject><saml2:NameID>legit@enterprise.com</saml2:NameID></saml2:Subject>
        <saml2:Conditions NotOnOrAfter="2026-11-02T13:00:00Z">
            <saml2:Audience>https://sp.myapp.io</saml2:Audience>
        </saml2:Conditions>
    </saml2:Assertion>
</saml2p:Response>
"#;

        let assertion = SamlParser::parse_unverified(valid_xml).unwrap();
        assert_eq!(
            assertion.destination.as_deref(),
            Some("https://sp.myapp.io/saml/acs")
        );

        // Strict validation pass
        let ok = SamlParser::validate_strict(
            &assertion,
            1700000000,
            Some("https://sp.myapp.io"),
            Some("https://idp.enterprise.com"),
            Some("https://sp.myapp.io/saml/acs"),
        );
        assert!(ok.is_ok());

        // Issuer mismatch rejection
        let bad_issuer = SamlParser::validate_strict(
            &assertion,
            1700000000,
            Some("https://sp.myapp.io"),
            Some("https://malicious-idp.com"),
            Some("https://sp.myapp.io/saml/acs"),
        );
        assert!(matches!(bad_issuer, Err(SamlError::IssuerMismatch { .. })));

        // Destination mismatch rejection
        let bad_dest = SamlParser::validate_strict(
            &assertion,
            1700000000,
            Some("https://sp.myapp.io"),
            Some("https://idp.enterprise.com"),
            Some("https://other-sp.com/acs"),
        );
        assert!(matches!(
            bad_dest,
            Err(SamlError::DestinationMismatch { .. })
        ));

        // 4. Legitimate Signed Response Envelope (Reference URI matches Response ID, not Assertion ID)
        let signed_response_envelope = r##"
<saml2p:Response xmlns:saml2p="urn:oasis:names:tc:SAML:2.0:protocol" ID="_resp_9999" Destination="https://sp.myapp.io/saml/acs">
    <ds:Signature xmlns:ds="http://www.w3.org/2000/09/xmldsig#">
        <ds:SignedInfo>
            <ds:Reference URI="#_resp_9999" />
        </ds:SignedInfo>
    </ds:Signature>
    <saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_assert_1111">
        <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
        <saml2:Subject><saml2:NameID>legit@enterprise.com</saml2:NameID></saml2:Subject>
    </saml2:Assertion>
</saml2p:Response>
"##;

        let res_signed_envelope = SamlParser::parse_unverified(signed_response_envelope);
        assert!(
            res_signed_envelope.is_ok(),
            "Standard signed Response envelope must be accepted"
        );
        let assertion = res_signed_envelope.unwrap();
        assert_eq!(assertion.id, "_assert_1111");
        assert_eq!(assertion.subject, "legit@enterprise.com");
    }

    #[test]
    fn test_saml_xsw_envelope_injection_prevention() {
        let response_envelope_xsw = r#"
<saml2p:Response xmlns:saml2p="urn:oasis:names:tc:SAML:2.0:protocol" Destination="https://sp.myapp.io/saml/acs">
    <saml2:Subject xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion">
        <saml2:NameID>attacker@evil.com</saml2:NameID>
    </saml2:Subject>
    <saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_legit123">
        <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
        <saml2:Subject><saml2:NameID>legit@enterprise.com</saml2:NameID></saml2:Subject>
        <saml2:Conditions NotOnOrAfter="2026-11-02T13:00:00Z">
            <saml2:Audience>https://sp.myapp.io</saml2:Audience>
        </saml2:Conditions>
    </saml2:Assertion>
</saml2p:Response>
"#;

        let assertion = SamlParser::parse_unverified(response_envelope_xsw).unwrap();
        assert_eq!(
            assertion.subject, "legit@enterprise.com",
            "NameID must be extracted strictly from inside Assertion subtree, ignoring envelope injection"
        );
    }

    #[test]
    fn test_enterprise_idp_metadata_entity_id_resolution() {
        let valid_metadata = r#"<EntityDescriptor xmlns="urn:oasis:names:tc:SAML:2.0:metadata" entityID="https://mock-idp.example.com"><IDPSSODescriptor /></EntityDescriptor>"#;
        let entity_id = SamlParser::parse_entity_id(valid_metadata).expect("parse valid entity id");
        assert_eq!(entity_id, "https://mock-idp.example.com");

        let missing_id = r#"<EntityDescriptor xmlns="urn:oasis:names:tc:SAML:2.0:metadata"><IDPSSODescriptor /></EntityDescriptor>"#;
        assert!(
            SamlParser::parse_entity_id(missing_id).is_err(),
            "missing entityID must fail"
        );

        let malformed = r#"<EntityDescriptor entityID="unclosed"#;
        assert!(
            SamlParser::parse_entity_id(malformed).is_err(),
            "malformed XML must fail"
        );
    }

    #[test]
    fn test_saml_timezone_offset_handling() {
        // 2026-11-02T12:00:00+02:00 in UTC is 2026-11-02T10:00:00Z
        // 2026-11-02T16:00:00+02:00 in UTC is 2026-11-02T14:00:00Z
        let xml_offset = r#"
<saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_tz123">
    <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
    <saml2:Subject><saml2:NameID>user@enterprise.com</saml2:NameID></saml2:Subject>
    <saml2:Conditions NotBefore="2026-11-02T12:00:00+02:00" NotOnOrAfter="2026-11-02T16:00:00+02:00">
        <saml2:Audience>https://sp.myapp.io</saml2:Audience>
    </saml2:Conditions>
</saml2:Assertion>
"#;

        let assertion = SamlParser::parse_unverified(xml_offset).unwrap();
        let nb = assertion.not_before.unwrap();
        let noa = assertion.not_on_or_after.unwrap();

        // In UTC: 2026-11-02T10:00:00Z should equal nb
        // Verify by parsing the UTC equivalent string
        let expected_utc_nb = parse_iso8601_strict("2026-11-02T10:00:00Z").unwrap();
        let expected_utc_noa = parse_iso8601_strict("2026-11-02T14:00:00Z").unwrap();

        assert_eq!(
            nb.timestamp() as u64,
            expected_utc_nb,
            "timezone offset must be converted to UTC"
        );
        assert_eq!(
            noa.timestamp() as u64,
            expected_utc_noa,
            "timezone offset must be converted to UTC"
        );
    }

    #[test]
    fn test_saml_malformed_conditions_fail_closed() {
        // Malformed NotBefore timestamp must NOT be silently ignored as None
        let xml_bad_time = r#"
<saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_bad_time">
    <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
    <saml2:Subject><saml2:NameID>user@enterprise.com</saml2:NameID></saml2:Subject>
    <saml2:Conditions NotBefore="poisoned-invalid-timestamp" NotOnOrAfter="2026-11-02T14:00:00Z" />
</saml2:Assertion>
"#;

        let res = SamlParser::parse_unverified(xml_bad_time);
        assert!(
            matches!(res, Err(SamlError::Malformed(_))),
            "malformed NotBefore timestamp must fail closed with Malformed error"
        );

        // Invalid date out of bounds (month 99)
        let xml_bad_date = r#"
<saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_bad_date">
    <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
    <saml2:Subject><saml2:NameID>user@enterprise.com</saml2:NameID></saml2:Subject>
    <saml2:Conditions NotBefore="2026-99-99T12:00:00Z" />
</saml2:Assertion>
"#;

        let res_date = SamlParser::parse_unverified(xml_bad_date);
        assert!(
            matches!(res_date, Err(SamlError::Malformed(_))),
            "out of bounds timestamp must fail closed"
        );

        // Day 29 on non-leap year 2026 must fail closed
        let xml_non_leap = r#"
<saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_bad_feb">
    <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
    <saml2:Subject><saml2:NameID>user@enterprise.com</saml2:NameID></saml2:Subject>
    <saml2:Conditions NotBefore="2026-02-29T12:00:00Z" />
</saml2:Assertion>
"#;
        assert!(matches!(
            SamlParser::parse_unverified(xml_non_leap),
            Err(SamlError::Malformed(_))
        ));

        // Day 31 on 30-day month April must fail closed
        let xml_bad_apr = r#"
<saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_bad_apr">
    <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
    <saml2:Subject><saml2:NameID>user@enterprise.com</saml2:NameID></saml2:Subject>
    <saml2:Conditions NotBefore="2026-04-31T12:00:00Z" />
</saml2:Assertion>
"#;
        assert!(matches!(
            SamlParser::parse_unverified(xml_bad_apr),
            Err(SamlError::Malformed(_))
        ));
    }

    #[test]
    fn test_saml_foreign_namespace_assertion_rejected() {
        // Assertion element bound to foreign namespace must be rejected as wrapping attack
        let foreign_xml = r#"
<evil:Assertion xmlns:evil="http://evil.com/fake-saml" ID="_hacked">
    <evil:Issuer>https://evil.com</evil:Issuer>
    <evil:Subject><evil:NameID>attacker@evil.com</evil:NameID></evil:Subject>
</evil:Assertion>
"#;
        let res = SamlParser::parse_unverified(foreign_xml);
        assert!(
            matches!(res, Err(SamlError::SignatureWrappingDetected(_))),
            "foreign namespace assertion must fail closed with SignatureWrappingDetected"
        );
    }

    #[test]
    fn test_saml_trust_boundary_exact_assertion_verified() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct TrustBoundaryVerifier {
            expected_assertion_id: String,
            verified_exact_node: Arc<AtomicBool>,
        }

        impl SamlSignatureVerifier for TrustBoundaryVerifier {
            fn verify_assertion_signature(
                &self,
                _raw_xml: &str,
                assertion_id: &str,
                assertion_xml: &str,
            ) -> Result<(), SamlError> {
                if assertion_id == self.expected_assertion_id
                    && assertion_xml.contains(&format!(r#"ID="{}""#, self.expected_assertion_id))
                {
                    self.verified_exact_node.store(true, Ordering::SeqCst);
                    Ok(())
                } else {
                    Err(SamlError::InvalidSignature(
                        "assertion node ID mismatch at trust boundary".into(),
                    ))
                }
            }
        }

        let saml_xml = r##"
<saml2p:Response xmlns:saml2p="urn:oasis:names:tc:SAML:2.0:protocol" ID="_resp_bound_1">
    <saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_assert_bound_42">
        <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
        <ds:Signature xmlns:ds="http://www.w3.org/2000/09/xmldsig#">
            <ds:SignedInfo>
                <ds:Reference URI="#_assert_bound_42" />
            </ds:SignedInfo>
        </ds:Signature>
        <saml2:Subject><saml2:NameID>corp@enterprise.com</saml2:NameID></saml2:Subject>
    </saml2:Assertion>
</saml2p:Response>
"##;

        let verified_flag = Arc::new(AtomicBool::new(false));
        let verifier = TrustBoundaryVerifier {
            expected_assertion_id: "_assert_bound_42".to_string(),
            verified_exact_node: Arc::clone(&verified_flag),
        };

        let assertion = SamlParser::parse_signed(saml_xml, &verifier).unwrap();
        assert_eq!(assertion.id, "_assert_bound_42");
        assert!(
            verified_flag.load(Ordering::SeqCst),
            "verifier must verify the exact assertion node consumed by the application"
        );
    }

    #[test]
    fn test_saml_default_namespace_without_prefix() {
        let raw_xml = r#"
<Assertion xmlns="urn:oasis:names:tc:SAML:2.0:assertion" ID="_noprefix_123">
    <Issuer>https://idp.simple.org</Issuer>
    <Subject><NameID>plain@simple.org</NameID></Subject>
    <AttributeStatement>
        <Attribute Name="role">
            <AttributeValue><![CDATA[Admin & Architect]]></AttributeValue>
        </Attribute>
    </AttributeStatement>
</Assertion>
"#;

        let assertion = SamlParser::parse_unverified(raw_xml).unwrap();
        assert_eq!(assertion.id, "_noprefix_123");
        assert_eq!(assertion.issuer, "https://idp.simple.org");
        assert_eq!(assertion.subject, "plain@simple.org");
        assert_eq!(
            assertion.attributes.get("role").unwrap(),
            &vec!["Admin & Architect".to_string()]
        );
    }

    #[test]
    fn test_saml_enveloped_document_signature_uri_empty() {
        let saml_xml = r##"
<saml2p:Response xmlns:saml2p="urn:oasis:names:tc:SAML:2.0:protocol" ID="_resp_123" Destination="https://sp.myapp.io/saml/acs">
    <ds:Signature xmlns:ds="http://www.w3.org/2000/09/xmldsig#">
        <ds:SignedInfo>
            <ds:Reference URI="" />
        </ds:SignedInfo>
    </ds:Signature>
    <saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_assert_456">
        <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
        <saml2:Subject><saml2:NameID>user@enterprise.com</saml2:NameID></saml2:Subject>
        <saml2:Conditions NotOnOrAfter="2026-11-02T13:00:00Z" />
    </saml2:Assertion>
</saml2p:Response>
"##;

        let assertion = SamlParser::parse_unverified(saml_xml)
            .expect("RFC 3275 URI='' should be accepted for root document");
        assert_eq!(assertion.id, "_assert_456");
        assert_eq!(assertion.subject, "user@enterprise.com");
    }

    #[test]
    fn test_saml_missing_expiration_fails_closed() {
        let saml_xml = r#"
<saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_noexp_123">
    <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
    <saml2:Subject><saml2:NameID>user@enterprise.com</saml2:NameID></saml2:Subject>
    <saml2:Conditions>
        <saml2:Audience>https://sp.myapp.io</saml2:Audience>
    </saml2:Conditions>
</saml2:Assertion>
"#;

        let assertion = SamlParser::parse_unverified(saml_xml).unwrap();
        let res = SamlParser::validate(&assertion, 1700000000, Some("https://sp.myapp.io"));
        assert!(matches!(res, Err(SamlError::MissingExpirationCondition)));
    }

    #[test]
    fn saml_signed_mode_requires_non_empty_assertion_id_and_matching_reference() {
        struct AlwaysAcceptVerifier;
        impl SamlSignatureVerifier for AlwaysAcceptVerifier {
            fn verify_assertion_signature(
                &self,
                _raw_xml: &str,
                _assertion_id: &str,
                _assertion_xml: &str,
            ) -> Result<(), SamlError> {
                Ok(())
            }
        }

        let verifier = AlwaysAcceptVerifier;

        // 1. Missing <ds:Signature>
        let no_sig = r#"
<saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_id1">
    <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
    <saml2:Subject><saml2:NameID>user@enterprise.com</saml2:NameID></saml2:Subject>
</saml2:Assertion>
"#;
        assert!(matches!(
            SamlParser::parse_signed(no_sig, &verifier),
            Err(SamlError::SignatureWrappingDetected(_))
        ));

        // 2. Empty <ds:SignedInfo> (no <ds:Reference>)
        let empty_signed_info = r#"
<saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_id2">
    <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
    <ds:Signature xmlns:ds="http://www.w3.org/2000/09/xmldsig#">
        <ds:SignedInfo />
    </ds:Signature>
    <saml2:Subject><saml2:NameID>user@enterprise.com</saml2:NameID></saml2:Subject>
</saml2:Assertion>
"#;
        assert!(matches!(
            SamlParser::parse_signed(empty_signed_info, &verifier),
            Err(SamlError::SignatureWrappingDetected(_))
        ));

        // 3. Missing Assertion/@ID
        let missing_assertion_id = r##"
<saml2p:Response xmlns:saml2p="urn:oasis:names:tc:SAML:2.0:protocol" ID="_resp3">
    <ds:Signature xmlns:ds="http://www.w3.org/2000/09/xmldsig#">
        <ds:SignedInfo>
            <ds:Reference URI="#_resp3" />
        </ds:SignedInfo>
    </ds:Signature>
    <saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion">
        <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
        <saml2:Subject><saml2:NameID>user@enterprise.com</saml2:NameID></saml2:Subject>
    </saml2:Assertion>
</saml2p:Response>
"##;
        assert!(matches!(
            SamlParser::parse_signed(missing_assertion_id, &verifier),
            Err(SamlError::SignatureWrappingDetected(_))
        ));

        // 4. Empty/whitespace Assertion/@ID
        let empty_assertion_id = r##"
<saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="   ">
    <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
    <ds:Signature xmlns:ds="http://www.w3.org/2000/09/xmldsig#">
        <ds:SignedInfo>
            <ds:Reference URI="#   " />
        </ds:SignedInfo>
    </ds:Signature>
    <saml2:Subject><saml2:NameID>user@enterprise.com</saml2:NameID></saml2:Subject>
</saml2:Assertion>
"##;
        assert!(matches!(
            SamlParser::parse_signed(empty_assertion_id, &verifier),
            Err(SamlError::SignatureWrappingDetected(_))
        ));

        // 5. Reference covers only Response/@ID, not Assertion/@ID
        let response_only_ref = r##"
<saml2p:Response xmlns:saml2p="urn:oasis:names:tc:SAML:2.0:protocol" ID="_resp5">
    <ds:Signature xmlns:ds="http://www.w3.org/2000/09/xmldsig#">
        <ds:SignedInfo>
            <ds:Reference URI="#_resp5" />
        </ds:SignedInfo>
    </ds:Signature>
    <saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_assert5">
        <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
        <saml2:Subject><saml2:NameID>user@enterprise.com</saml2:NameID></saml2:Subject>
    </saml2:Assertion>
</saml2p:Response>
"##;
        assert!(matches!(
            SamlParser::parse_signed(response_only_ref, &verifier),
            Err(SamlError::SignatureWrappingDetected(_))
        ));
    }

    #[test]
    fn saml_issuer_anchoring_and_rfc3339_timestamp_bounds() {
        // 1. Nested <Advice><Issuer> cannot spoof Assertion <Issuer>
        let advice_spoof = r#"
<saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_adv1">
    <saml2:Advice>
        <saml2:Issuer>https://evil-advice-spoof.example.com</saml2:Issuer>
    </saml2:Advice>
    <saml2:Issuer>https://idp.enterprise.com</saml2:Issuer>
    <saml2:Subject><saml2:NameID>user@enterprise.com</saml2:NameID></saml2:Subject>
</saml2:Assertion>
"#;
        let parsed = SamlParser::parse_unverified(advice_spoof).unwrap();
        assert_eq!(parsed.issuer, "https://idp.enterprise.com");

        // 2. Duplicate conflicting Assertion <Issuer>s fail closed with SignatureWrappingDetected
        let duplicate_issuers = r#"
<saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_dup1">
    <saml2:Issuer>https://idp-a.enterprise.com</saml2:Issuer>
    <saml2:Issuer>https://idp-b.enterprise.com</saml2:Issuer>
    <saml2:Subject><saml2:NameID>user@enterprise.com</saml2:NameID></saml2:Subject>
</saml2:Assertion>
"#;
        assert!(matches!(
            SamlParser::parse_unverified(duplicate_issuers),
            Err(SamlError::SignatureWrappingDetected(_))
        ));

        // 3. Comment-split <Issuer> chunks accumulate cleanly
        let comment_split = r#"
<saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_csplit">
    <saml2:Issuer>https://idp.<!-- injected -->enterprise.com/saml</saml2:Issuer>
    <saml2:Subject><saml2:NameID>user@enterprise.com</saml2:NameID></saml2:Subject>
</saml2:Assertion>
"#;
        let split_parsed = SamlParser::parse_unverified(comment_split).unwrap();
        assert_eq!(split_parsed.issuer, "https://idp.enterprise.com/saml");

        // 4. Response <Issuer> acts as fallback when Assertion lacks one
        let response_fallback = r#"
<saml2p:Response xmlns:saml2p="urn:oasis:names:tc:SAML:2.0:protocol" ID="_rfb">
    <saml2:Issuer xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion">https://idp-response-fallback.com</saml2:Issuer>
    <saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_afb">
        <saml2:Subject><saml2:NameID>user@enterprise.com</saml2:NameID></saml2:Subject>
    </saml2:Assertion>
</saml2p:Response>
"#;
        let fallback_parsed = SamlParser::parse_unverified(response_fallback).unwrap();
        assert_eq!(fallback_parsed.issuer, "https://idp-response-fallback.com");

        // 5. RFC 3339 / ISO 8601 timestamp bounds (rejects bad offsets, non-ASCII UTF-8, spaces, pre-1970)
        for bad in [
            "2026-11-02T12:00:00+24:00",
            "2026-11-02T12:00:00+00:60",
            "2026-11-02T12:00:00+1é2",
            "2026-11-02T12:00:00+-05:00",
            "2026-11-02 10:00:00Z",
            "1969-12-31T23:59:59Z",
        ] {
            assert!(
                matches!(parse_iso8601_strict(bad), Err(SamlError::Malformed(_))),
                "timestamp '{bad}' must be rejected as Malformed"
            );
        }
    }
}
