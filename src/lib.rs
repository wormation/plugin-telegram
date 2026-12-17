use serde_json::{Value, json};
use wormation_plugin_sdk::guest_v3::{self as api, *};

const KIND: &str = "telegram.messages";
const BASE: &str = "https://api.telegram.org";
const LIMIT: u32 = 10 * 1024 * 1024;
struct Telegram;

impl api::exports::wormation::node::node::Guest for Telegram {
    fn descriptors() -> Vec<Descriptor> {
        vec![Descriptor{kind:KIND.into(),display_name:"Telegram".into(),category:"Integrations".into(),
            description:"Send a message with a Telegram bot.".into(),
            icon:"send".into(),inputs:vec!["main".into()],outputs:vec!["main".into()],
            dynamic_outputs:false,automatic_retry:true,requires:vec![Capability::Batch,Capability::Http,Capability::Expressions],
            config_schema:json!({"httpBodyMiB":10,"fields":[
                {"name":"operation","label":"Operation","type":"select","default":"send","options":[{"value":"send","label":"Send message"}],"runtimeExpression":false},
                {"name":"baseUrl","label":"API base URL","type":"string","default":BASE,"runtimeExpression":false},
                {"name":"body","label":"JSON payload","type":"code","expression":true,"default":"{}"}
            ]}).to_string()}]
    }
    fn output_ports(_: String, _: String) -> Vec<String> {
        vec!["main".into()]
    }
    fn execute(kind: String, ctx: Context) -> Result<NodeResult, NodeError> {
        if kind != KIND || ctx.resumed {
            return Err(NodeError::Config(
                "Expected a fresh Telegram invocation".into(),
            ));
        }
        let batch = ctx
            .batch
            .ok_or_else(|| NodeError::Config("Expected a batch window".into()))?;
        let config: Value = serde_json::from_str(&ctx.config)
            .map_err(|_| NodeError::Config("Invalid configuration".into()))?;
        validate(&config).map_err(NodeError::Config)?;
        let mut rows = Vec::new();
        for port in ctx.inputs.iter().filter(|p| p.port == "main") {
            let items: Vec<serde::de::IgnoredAny> = serde_json::from_str(&port.items)
                .map_err(|_| NodeError::Config("Invalid input".into()))?;
            for index in 0..items.len() {
                let source = Source {
                    port: "main".into(),
                    index: batch.offset + index as u32,
                };
                let result = request(&config, |field| {
                    serde_json::from_str(&host::render(field, &source)?)
                        .map_err(|_| format!("Invalid {field}"))
                })
                .and_then(|req| host::http_fetch(&req))
                .and_then(envelope);
                match result {
                    Ok(item) => rows.push(Outcome::Item(OutputItem {
                        port: "main".into(),
                        item,
                        origin: Some(source),
                    })),
                    Err(message) => {
                        rows.push(Outcome::Failure(ItemError {
                            origin: source,
                            message,
                        }));
                        if !ctx.collect_item_errors {
                            break;
                        }
                    }
                }
            }
        }
        Ok(NodeResult::Output(rows))
    }
}
api::export_v3!(Telegram with_types_in api);

fn validate(config: &Value) -> Result<(), String> {
    if config["baseUrl"]
        .as_str()
        .unwrap_or(BASE)
        .trim_end_matches('/')
        != BASE
    {
        return Err("Use https://api.telegram.org for Telegram".into());
    }
    if config["operation"].as_str().unwrap_or("send") != "send" {
        return Err("select a supported operation".into());
    }
    if config["query"]
        .as_array()
        .is_some_and(|pairs| !pairs.is_empty())
    {
        return Err("Telegram accepts message parameters in the JSON body only".into());
    }
    Ok(())
}

fn text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn request(
    config: &Value,
    render: impl Fn(&str) -> Result<Value, String>,
) -> Result<host::HttpRequest, String> {
    let mut req = host::HttpRequest {
        url: format!("{BASE}/sendMessage"),
        method: "POST".into(),
        headers: vec![],
        body: None,
        timeout_ms: 30000,
        max_response_bytes: LIMIT,
    };

    let raw = if config["body"].is_string() {
        text(&render("body")?)
    } else {
        "{}".into()
    };
    let value: Value = if raw.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&raw).map_err(|_| "body is not valid JSON")?
    };
    req.body = Some(value.to_string().into_bytes());
    req.headers
        .push(("content-type".into(), "application/json".into()));
    Ok(req)
}

fn envelope(reply: host::HttpResponse) -> Result<String, String> {
    let body: Value = if reply.body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&reply.body).map_err(|_| "response is not valid JSON")?
    };
    if !(200..300).contains(&reply.status) {
        return Err(format!(
            "request failed with status {}: {}",
            reply.status,
            String::from_utf8_lossy(&reply.body)
                .chars()
                .take(500)
                .collect::<String>()
        ));
    }
    let mut headers = std::collections::BTreeMap::<String, String>::new();
    for (name, value) in reply.headers {
        headers
            .entry(name)
            .and_modify(|previous| {
                previous.push_str(", ");
                previous.push_str(&value);
            })
            .or_insert(value);
    }
    Ok(json!({"status":reply.status,"headers":headers,"body":body}).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_route_and_typed_payload() {
        let body = json!({"chat_id":-100123,"text":"Grüße 👋","disable_notification":true});
        let req = request(&json!({"body":"{{ $json }}"}), |_| Ok(body.clone())).unwrap();
        assert_eq!(req.url, "https://api.telegram.org/sendMessage");
        assert_eq!(req.method, "POST");
        assert_eq!(
            serde_json::from_slice::<Value>(&req.body.unwrap()).unwrap(),
            body
        );
        assert!(request(&json!({"body":"{"}), |_| Ok(json!("{"))).is_err());
    }

    #[test]
    fn reject_route_changes() {
        assert!(validate(&json!({"query":[]})).is_ok());
        for config in [
            json!({"operation":"getMe"}),
            json!({"baseUrl":"https://other.invalid"}),
            json!({"query":[{"name":"chat_id","value":"1"}]}),
        ] {
            assert!(validate(&config).is_err());
        }
    }

    #[test]
    fn provider_response() {
        let reply = |status| host::HttpResponse {
            status,
            headers: vec![("x".into(), "a".into()), ("x".into(), "b".into())],
            body: br#"{"ok":false,"description":"Forbidden"}"#.to_vec(),
        };
        let item: Value = serde_json::from_str(&envelope(reply(200)).unwrap()).unwrap();
        assert_eq!(item["headers"]["x"], "a, b");
        assert_eq!(item["body"]["ok"], false);
        assert!(envelope(reply(403)).unwrap_err().contains("Forbidden"));
    }
}
