use serde_json::{Value, json};
use std::cell::Cell;
use wormation_plugin_sdk::guest_v3::{self as api, *};

const KIND: &str = "telegram.messages";
const BASE: &str = "https://api.telegram.org";
const LIMIT: u32 = 10 * 1024 * 1024;
const MAX_ITEMS: usize = 100_000;
const MAX_BYTES: usize = 16 * 1024 * 1024;

// The host keeps one guest instance across all windows of an execution.
#[derive(Clone, Copy, Default)]
struct Budget {
    count: usize,
    bytes: usize,
}

thread_local! {
    static OUTPUT: Cell<Budget> = Cell::default();
}

impl Budget {
    fn charge(&mut self, size: usize) -> Result<(), String> {
        let bytes = self.bytes + size + if self.count == 0 { 2 } else { 1 };
        if bytes > MAX_BYTES {
            return Err("Telegram output exceeds 16 MiB".into());
        }
        self.bytes = bytes;
        self.count += 1;
        Ok(())
    }
}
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
                {"name":"body","label":"JSON payload","type":"code","expression":true,"default":"{}"},
                {"name":"useRawData","label":"Raw data (full response)","type":"boolean","widget":"checkbox","runtimeExpression":false,"default":false}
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
        let raw = validate(&config).map_err(NodeError::Config)?;
        let mut budget = if batch.offset == 0 {
            Budget::default()
        } else {
            OUTPUT.get()
        };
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
                .and_then(|reply| response(reply, raw));
                match result {
                    Ok(value) => emit(value, &source, &mut budget, &mut rows)
                        .map_err(NodeError::Execution)?,
                    Err(message) => {
                        rows.push(Outcome::Failure(ItemError {
                            origin: source,
                            message,
                        }));
                        if !ctx.collect_item_errors {
                            return Ok(NodeResult::Output(rows));
                        }
                    }
                }
            }
        }
        OUTPUT.set(budget);
        Ok(NodeResult::Output(rows))
    }
}
api::export_v3!(Telegram with_types_in api);

fn validate(config: &Value) -> Result<bool, String> {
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
    match config.get("useRawData") {
        None => Ok(false),
        Some(Value::Bool(raw)) => Ok(*raw),
        _ => Err("useRawData must be a boolean".into()),
    }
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

fn response(reply: host::HttpResponse, raw: bool) -> Result<Value, String> {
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
    if !raw {
        return Ok(body);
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
    Ok(json!({"status":reply.status,"headers":headers,"body":body}))
}

fn emit(
    value: Value,
    source: &Source,
    budget: &mut Budget,
    rows: &mut Vec<Outcome>,
) -> Result<(), String> {
    let values = match value {
        Value::Array(values) => values,
        Value::Null => vec![json!({})],
        other => vec![other],
    };
    if values.len() > MAX_ITEMS - budget.count {
        return Err("Telegram output exceeds 100,000 items".into());
    }
    for value in values {
        let item = if value.is_object() {
            value.to_string()
        } else {
            format!(r#"{{"value":{value}}}"#)
        };
        budget.charge(item.len())?;
        rows.push(Outcome::Item(OutputItem {
            port: "main".into(),
            item,
            origin: Some(source.clone()),
        }));
    }
    Ok(())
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
        let item = response(reply(200), true).unwrap();
        assert_eq!(item["headers"]["x"], "a, b");
        assert_eq!(item["body"]["ok"], false);
        assert_eq!(response(reply(200), false).unwrap(), item["body"]);
        assert!(
            response(reply(403), false)
                .unwrap_err()
                .contains("Forbidden")
        );
    }

    #[test]
    fn response_modes_and_origins() {
        assert!(!validate(&json!({})).unwrap());
        assert!(!validate(&json!({"useRawData":false})).unwrap());
        assert!(validate(&json!({"useRawData":true})).unwrap());
        for invalid in [json!("true"), json!(1), Value::Null] {
            assert!(validate(&json!({"useRawData":invalid})).is_err());
        }
        let mut budget = Budget::default();
        let mut rows = vec![];
        for (index, body, expected) in [
            (0, json!([]), json!([])),
            (
                1,
                json!([{"id":1},2,null,[3],2]),
                json!([{"id":1},{"value":2},{"value":null},{"value":[3]},{"value":2}]),
            ),
            (
                2,
                json!({"items":[1,2],"next":"p"}),
                json!([{"items":[1,2],"next":"p"}]),
            ),
            (
                3,
                json!({"id":7,"body":"note","headers":[],"status":"open"}),
                json!([{"id":7,"body":"note","headers":[],"status":"open"}]),
            ),
            (4, Value::Null, json!([{}])),
            (5, json!(false), json!([{"value":false}])),
            (6, json!("ok"), json!([{"value":"ok"}])),
            (15, json!(""), json!([{"value":""}])),
        ] {
            let source = Source {
                port: "main".into(),
                index,
            };
            let reply = || host::HttpResponse {
                status: 200,
                headers: vec![],
                body: body.to_string().into_bytes(),
            };
            let before = rows.len();
            emit(
                response(reply(), false).unwrap(),
                &source,
                &mut budget,
                &mut rows,
            )
            .unwrap();
            let items: Vec<Value> = rows[before..]
                .iter()
                .map(|row| {
                    let Outcome::Item(row) = row else { panic!() };
                    let origin = row.origin.as_ref().unwrap();
                    assert_eq!(origin.port, "main");
                    assert_eq!(origin.index, index);
                    serde_json::from_str(&row.item).unwrap()
                })
                .collect();
            assert_eq!(Value::Array(items), expected);
            assert_eq!(
                response(reply(), true).unwrap(),
                json!({"status":200,"headers":{},"body":body})
            );
        }
    }

    #[test]
    fn cumulative_limits() {
        let source = Source {
            port: "main".into(),
            index: 15,
        };
        let mut rows = vec![];
        let mut budget = Budget {
            count: MAX_ITEMS - 1,
            bytes: MAX_BYTES - 3,
        };
        assert!(emit(json!([{}, {}]), &source, &mut budget, &mut rows).is_err());
        assert!(rows.is_empty());
        emit(json!({}), &source, &mut budget, &mut rows).unwrap();
        assert_eq!(budget.bytes, MAX_BYTES);
        assert!(emit(json!({}), &source, &mut budget, &mut rows).is_err());
        budget.count -= 1;
        assert!(emit(json!({}), &source, &mut budget, &mut rows).is_err());
        assert_eq!(rows.len(), 1);
    }
}
