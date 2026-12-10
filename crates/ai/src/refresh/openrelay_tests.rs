#[cfg(test)]
#[path = "../../../types/tests/support/scratch.rs"]
mod scratch;

#[cfg(test)]
mod tests {
    use super::super::{
        OPENRELAY_ANTHROPIC_URL, OPENRELAY_CHAT_URL, SCHEMA, cache_path, write_atomic,
        write_openrelay,
    };
    use super::scratch::Scratch;
    use serde_json::{Value, json};
    use std::error::Error;

    const FIXTURE: &str = include_str!("../../tests/fixtures/openrelay_models.json");

    #[test]
    fn openrelay_refresh_maps_protocols_and_metadata_and_replaces_cache()
    -> Result<(), Box<dyn Error>> {
        let scratch = Scratch::new("openrelay-refresh")?;
        let cache = cache_path(&scratch, "openrelay");
        write_atomic(
            &cache,
            &json!({"schema": SCHEMA, "openai-completions": {"removed-model": {}}}),
        )?;
        let list: Value = serde_json::from_str(FIXTURE)?;
        assert_eq!(write_openrelay(&scratch, &list)?, 4);
        let catalog: Value = serde_json::from_slice(&std::fs::read(&cache)?)?;

        let chat = &catalog["openai-completions"]["databricks-kimi-k3-1-pro"];
        let anthropic = &catalog["anthropic-messages"]["databricks-kimi-k3-1-pro"];
        let responses = &catalog["openai-responses"]["bedrock-gpt-6-luna"];
        let haiku = &catalog["anthropic-messages"]["claude-haiku-4-5"];
        assert_eq!(chat["id"], "databricks-kimi-k3-1-pro");
        assert_eq!(chat["name"], "Databricks · Kimi K3.1 Pro");
        assert_eq!(chat["baseUrl"], OPENRELAY_CHAT_URL);
        assert_eq!(chat["input"], json!(["text", "image"]));
        assert_eq!(chat["reasoning"], true);
        assert_eq!(chat["contextWindow"], 1_048_576);
        assert_eq!(chat["maxTokens"], 1_048_576);
        assert_eq!(chat["cost"]["input"], json!(2));
        assert_eq!(chat["cost"]["cacheWrite"], json!(0));
        assert_eq!(
            chat["thinkingLevelMap"],
            json!({"off": "none", "max": "max", "none": "none"})
        );
        assert_eq!(anthropic["api"], "anthropic-messages");
        assert_eq!(anthropic["baseUrl"], OPENRELAY_ANTHROPIC_URL);
        assert_eq!(anthropic["input"], json!(["text", "image"]));
        assert_eq!(
            anthropic["thinkingLevelMap"],
            json!({"off": "none", "max": "max", "none": "none"})
        );
        assert!(
            catalog["openai-responses"]
                .get("databricks-kimi-k3-1-pro")
                .is_none()
        );
        assert_eq!(responses["api"], "openai-responses");
        assert!(responses.get("thinkingLevelMap").is_none());
        assert_eq!(responses["baseUrl"], OPENRELAY_CHAT_URL);
        assert_eq!(haiku["reasoning"], false);
        assert!(haiku.get("thinkingLevelMap").is_none());
        assert!(
            catalog["openai-completions"]
                .get("bedrock-gpt-6-luna")
                .is_none()
        );
        assert!(
            catalog["anthropic-messages"]
                .get("bedrock-gpt-6-luna")
                .is_none()
        );
        assert!(catalog["openai-completions"].get("removed-model").is_none());
        Ok(())
    }

    #[test]
    fn openrelay_reasoning_map_keeps_off_null_without_none_effort() {
        let entry = serde_json::Map::from_iter([(
            "variants".to_owned(),
            json!({"max": {"reasoningEffort": "max"}}),
        )]);
        assert_eq!(
            super::super::openrelay_thinking_level_map(&entry, true),
            Ok((true, Some(json!({"max": "max", "off": null}))))
        );
        let entry = serde_json::Map::from_iter([(
            "variants".to_owned(),
            json!({"none": {"reasoningEffort": "low"}}),
        )]);
        assert_eq!(
            super::super::openrelay_thinking_level_map(&entry, true),
            Ok((true, Some(json!({"none": "low", "off": null}))))
        );
    }

    #[test]
    fn malformed_or_empty_openrelay_response_keeps_existing_cache() -> Result<(), Box<dyn Error>> {
        let scratch = Scratch::new("openrelay-refresh-failure")?;
        let list: Value = serde_json::from_str(FIXTURE)?;
        write_openrelay(&scratch, &list)?;
        let cache = cache_path(&scratch, "openrelay");
        let before = std::fs::read(&cache)?;
        for invalid in [
            json!({"data": []}),
            json!({"data": "not-an-array"}),
            json!({"data": [{"id": "bad-model", "protocols": "chat"}]}),
            json!({"data": [{"id": "missing-output", "protocols": ["chat"], "context_window": 100, "cost": {"input": 1, "output": 1}}]}),
        ] {
            assert!(write_openrelay(&scratch, &invalid).is_err());
            assert_eq!(std::fs::read(&cache)?, before);
        }
        for variants in [
            json!("not-an-object"),
            json!({"max": null}),
            json!({"max": {"reasoningEffort": 3}}),
        ] {
            let mut invalid = list.clone();
            invalid["data"][0]["variants"] = variants;
            assert!(write_openrelay(&scratch, &invalid).is_err());
            assert_eq!(std::fs::read(&cache)?, before);
        }
        Ok(())
    }
}
