//! Per-model notices for selected primary/fallback rows. Pure configuration
//! inspection: no runtime globals, credentials, file access, or network calls.

use super::network_check::{NetworkChecks, Transport};
use super::{ModelRef, Provider, microsoft_endpoint, options};
use crate::i18n::t;
use crate::openrouter::{AUTO_LANGUAGE, Config};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ModelNotice {
    pub text: &'static str,
    pub is_error: bool,
}

/// The caller controls placement: render only beneath a selected model, never
/// as provider-wide copy or next to unselected search results.
pub fn model_notices(config: &Config, id: &str) -> Vec<ModelNotice> {
    let model = ModelRef::parse(id);
    let options = options(config, id);
    let mut notices = Vec::new();

    // Published direct API conditions, checked against the separate batch and
    // realtime references. Do not infer these prices for OpenRouter routes.
    // https://elevenlabs.io/docs/api-reference/speech-to-text/convert
    // https://elevenlabs.io/docs/api-reference/speech-to-text/v-1-speech-to-text-realtime
    if model.provider == Provider::ElevenLabs {
        let text = match model.model {
            "scribe_v3" | "scribe_v2" => Some(t(
                "Using keyterms adds 20% to the price. Over 100 terms also means a 20-second minimum charge per request.",
            )),
            "scribe_v3_live" | "scribe_v2_realtime" => {
                Some(t("Using keyterms adds 20% to the price."))
            }
            _ => None,
        };
        if let Some(text) = text {
            notices.push(ModelNotice {
                text,
                is_error: false,
            });
        }
    }

    if model.provider == Provider::Microsoft {
        let requirement = match model.model {
            "MAI-Transcribe-2.5" | "MAI-Transcribe-2" => Some((
                false,
                t("Check the Microsoft resource endpoint in Providers → Advanced → Microsoft."),
            )),
            "MAI-Transcribe-2-Streaming" => Some((
                true,
                if config.microsoft.uses_speech_streaming() {
                    t("Check the Microsoft resource endpoint in Providers → Advanced → Microsoft.")
                } else {
                    t(
                        "Check the Microsoft Realtime endpoint and deployment in Providers → Advanced → Microsoft.",
                    )
                },
            )),
            _ => None,
        };
        if let Some((streaming, text)) = requirement
            && microsoft_endpoint(config, streaming).is_err()
        {
            notices.push(ModelNotice {
                text,
                is_error: true,
            });
        }
    }

    if model.provider == Provider::Deepgram
        && model.model == "nova-2"
        && options.streaming
        && options.language == AUTO_LANGUAGE
    {
        notices.push(ModelNotice {
            text: t("Nova-2 uses recorded audio with Auto. Choose an explicit language to stream."),
            is_error: false,
        });
    }

    if model.provider == Provider::Grok
        && model.model == "grok-voice-transcribe-2.0"
        && options.smart_format
        && !super::batch::grok_format_supported(&options.language)
    {
        notices.push(ModelNotice {
            text: if options.language == AUTO_LANGUAGE {
                t("Smart formatting is inactive with Auto. Choose a supported language to enable it.")
            } else {
                t("Smart formatting is inactive for this language. Choose a supported language to enable it.")
            },
            is_error: false,
        });
    }

    if model.provider == Provider::Meta && super::meta::language_bias(&options.language).is_err() {
        notices.push(ModelNotice {
            text: t("Muse Voice does not support this language hint. Choose Auto or a supported language."),
            is_error: true,
        });
    }

    notices
}

/// Existing notices plus warnings from the last on-demand network check.
/// Check results never alter saved selections; they only explain which
/// transport is currently usable on this network.
pub fn model_notices_with_network(
    config: &Config,
    id: &str,
    checks: &NetworkChecks,
) -> Vec<ModelNotice> {
    let mut notices = model_notices(config, id);
    let model = ModelRef::parse(id);
    let caps = model.capabilities();
    let options = options(config, id);
    let batch_failed = caps.batch && checks.failed(model.provider, Transport::Batch);
    let stream_failed = caps.streaming && checks.failed(model.provider, Transport::Streaming);
    let corporate = config.transcription.corporate_network_retry;
    let stream_ready = caps.streaming
        && options.streaming
        && model.can_stream_language(&options.language)
        && !stream_failed;
    let batch_ready = caps.batch && !batch_failed;
    let notice = match (batch_failed, stream_failed, caps.batch, caps.streaming) {
        (true, true, _, _) => Some((
            t("Both recorded audio and live streaming failed the last network check."),
            true,
        )),
        (true, false, true, true) => Some((
            if corporate && stream_ready {
                t("Recorded audio failed the last network check; live streaming will be used.")
            } else if !corporate {
                t(
                    "Recorded audio failed the last network check; enable Corporate network retry to use live streaming.",
                )
            } else if stream_ready {
                t("Recorded audio failed the last network check; live streaming remains available.")
            } else {
                t("Recorded audio failed the last network check.")
            },
            true,
        )),
        (false, true, true, true) => Some((
            if corporate && batch_ready {
                t("Live streaming failed the last network check; recorded audio will be used.")
            } else {
                t("Live streaming failed the last network check; recorded audio remains available.")
            },
            true,
        )),
        (true, false, true, false) => Some((
            t("Recorded audio failed the last network check on this network."),
            true,
        )),
        (false, true, false, true) => Some((
            t("Live streaming failed the last network check on this network."),
            true,
        )),
        _ => None,
    };
    if let Some((text, is_error)) = notice {
        notices.push(ModelNotice { text, is_error });
    }
    notices
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ModelOptions;

    fn profile(config: &mut Config, id: &str, options: ModelOptions) {
        config
            .transcription
            .model_options
            .insert(ModelRef::parse(id).key(), options);
    }

    #[test]
    fn microsoft_notices_follow_the_correct_endpoint_and_disappear_when_configured() {
        let mut config = Config::default();
        for id in [
            "microsoft::MAI-Transcribe-2.5",
            "microsoft::MAI-Transcribe-2",
            "microsoft::MAI-Transcribe-2-Streaming",
        ] {
            let notices = model_notices(&config, id);
            assert_eq!(notices.len(), 1);
            assert!(notices[0].is_error);
            assert!(notices[0].text.contains("Providers → Advanced → Microsoft"));
        }
        config.microsoft.endpoint = "https://fixture.cognitiveservices.azure.com".into();
        assert!(model_notices(&config, "microsoft::MAI-Transcribe-2.5").is_empty());
        assert!(model_notices(&config, "microsoft::MAI-Transcribe-2").is_empty());
        assert!(model_notices(&config, "microsoft::MAI-Transcribe-2-Streaming").is_empty());
        config.microsoft.streaming_endpoint = "https://fixture.services.ai.azure.com".into();
        assert!(
            model_notices(&config, "microsoft::MAI-Transcribe-2-Streaming").is_empty(),
            "Speech streaming shares the batch resource without a deployment"
        );
        config.microsoft.deployment = "fixture-deployment".into();
        assert!(model_notices(&config, "microsoft::MAI-Transcribe-2-Streaming").is_empty());
        config.microsoft.streaming_endpoint =
            "https://fixture.services.ai.azure.com.evil.test".into();
        assert!(model_notices(&config, "microsoft::MAI-Transcribe-2-Streaming")[0].is_error);
        for id in [
            "microsoft/mai-transcribe-2",
            "microsoft::unknown",
            "openrouter::microsoft/mai-transcribe-2",
        ] {
            assert!(model_notices(&config, id).is_empty());
        }
    }

    #[test]
    fn network_check_notices_describe_blocked_transports_without_changing_checks() {
        use crate::providers::network_check::{
            CheckOutcome, EndpointCheck, NetworkChecks, Transport,
        };
        let config = Config::default();
        let mut checks = NetworkChecks::default();
        checks.insert(EndpointCheck {
            provider: Provider::Deepgram,
            transport: Transport::Batch,
            model: "deepgram::nova-3".into(),
            outcome: CheckOutcome::Blocked,
            latency_ms: 12,
            checked_at_ms: crate::events::now_ms(),
        });
        let notices = model_notices_with_network(&config, "deepgram::nova-3", &checks);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].is_error);
        assert!(notices[0].text.contains("Corporate network retry"));
        let mut corporate = config.clone();
        corporate.transcription.corporate_network_retry = true;
        let notices = model_notices_with_network(&corporate, "deepgram::nova-3", &checks);
        assert!(notices[0].text.contains("live streaming will be used"));

        checks.insert(EndpointCheck {
            provider: Provider::OpenAi,
            transport: Transport::Streaming,
            model: "openai::gpt-live-transcribe".into(),
            outcome: CheckOutcome::Blocked,
            latency_ms: 12,
            checked_at_ms: crate::events::now_ms(),
        });
        let notices = model_notices_with_network(&config, "openai::gpt-live-transcribe", &checks);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].text.contains("Live streaming failed"));
        let none = model_notices_with_network(
            &config,
            "openai::gpt-live-transcribe",
            &NetworkChecks::default(),
        );
        assert!(none.is_empty());
    }

    #[test]
    fn meta_language_warning_is_only_beneath_the_affected_selected_model() {
        let mut config = Config::default();
        let id = "meta::muse-voice-transcribe-1.0";
        for language in ["auto", "pt", "en"] {
            profile(
                &mut config,
                id,
                ModelOptions {
                    language: language.into(),
                    ..Default::default()
                },
            );
            assert!(model_notices(&config, id).is_empty());
        }
        profile(
            &mut config,
            id,
            ModelOptions {
                language: "ru".into(),
                ..Default::default()
            },
        );
        let notices = model_notices(&config, id);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].is_error);
        assert!(model_notices(&config, "openai::gpt-transcribe").is_empty());
        assert!(model_notices(&config, "meta/muse-voice-transcribe-1.0").is_empty());
    }

    #[test]
    fn elevenlabs_prices_are_conditional_and_specific_to_the_known_direct_model() {
        let config = Config::default();
        for id in ["elevenlabs::scribe_v3", "elevenlabs::scribe_v2"] {
            let batch = model_notices(&config, id);
            assert_eq!(
                batch,
                [ModelNotice {
                    text: "Using keyterms adds 20% to the price. Over 100 terms also means a 20-second minimum charge per request.",
                    is_error: false,
                }]
            );
        }
        for id in [
            "elevenlabs::scribe_v3_live",
            "elevenlabs::scribe_v2_realtime",
        ] {
            let realtime = model_notices(&config, id);
            assert_eq!(
                realtime,
                [ModelNotice {
                    text: "Using keyterms adds 20% to the price.",
                    is_error: false,
                }]
            );
            assert!(
                realtime
                    .iter()
                    .all(|notice| !notice.text.contains("minimum") && !notice.text.contains("100"))
            );
        }
        for id in [
            "elevenlabs::scribe_v1",
            "elevenlabs::unknown",
            "elevenlabs/scribe_v3",
            "elevenlabs/scribe_v3_live",
            "elevenlabs/scribe_v2",
            "elevenlabs/scribe_v2_realtime",
            "openrouter::elevenlabs/scribe_v2",
            "openrouter::elevenlabs::scribe_v2",
            "openai::scribe_v2",
        ] {
            assert!(
                model_notices(&config, id).is_empty(),
                "unexpected notice for {id}"
            );
        }
    }

    #[test]
    fn live_only_models_always_stream_and_never_warn_about_being_skipped() {
        let mut config = Config::default();
        for id in [
            "openai::gpt-live-transcribe",
            "elevenlabs::scribe_v3_live",
            "elevenlabs::scribe_v2_realtime",
            "google::gemini-3.5-transcribe-live",
        ] {
            profile(
                &mut config,
                id,
                ModelOptions {
                    streaming: false,
                    ..Default::default()
                },
            );
            assert!(crate::providers::is_realtime_only(id));
            assert!(crate::providers::options(&config, id).streaming);
            assert!(
                model_notices(&config, id)
                    .iter()
                    .all(|notice| !notice.is_error)
            );
        }
    }

    #[test]
    fn nova_two_auto_note_is_removed_when_language_is_explicit_or_streaming_is_off() {
        let id = "deepgram::nova-2";
        let mut config = Config::default();
        let notices = model_notices(&config, id);
        assert_eq!(notices.len(), 1);
        assert!(!notices[0].is_error);
        assert!(notices[0].text.contains("recorded audio"));
        for options in [
            ModelOptions {
                language: "pt".into(),
                ..Default::default()
            },
            ModelOptions {
                streaming: false,
                ..Default::default()
            },
        ] {
            profile(&mut config, id, options);
            assert!(model_notices(&config, id).is_empty());
        }
        for id in [
            "deepgram::nova-3",
            "deepgram/nova-2",
            "deepgram::nova-2-future",
        ] {
            assert!(model_notices(&config, id).is_empty());
        }
    }

    #[test]
    fn grok_format_note_uses_the_adapter_language_rules_and_follows_the_toggle() {
        let id = "grok::grok-voice-transcribe-2.0";
        let mut config = Config::default();
        for language in ["auto", "ko"] {
            profile(
                &mut config,
                id,
                ModelOptions {
                    language: language.into(),
                    smart_format: true,
                    ..Default::default()
                },
            );
            let notices = model_notices(&config, id);
            assert_eq!(notices.len(), 1);
            assert!(!notices[0].is_error);
            assert!(notices[0].text.contains("inactive"));
            profile(
                &mut config,
                id,
                ModelOptions {
                    language: language.into(),
                    smart_format: false,
                    ..Default::default()
                },
            );
            assert!(model_notices(&config, id).is_empty());
        }
        profile(
            &mut config,
            id,
            ModelOptions {
                language: "pt".into(),
                smart_format: true,
                ..Default::default()
            },
        );
        assert!(model_notices(&config, id).is_empty());
        for other in [
            "grok::unknown",
            "x-ai/grok-voice-transcribe-2.0",
            "google::gemini-3.5-transcribe",
        ] {
            assert!(model_notices(&config, other).is_empty());
        }
    }
}
