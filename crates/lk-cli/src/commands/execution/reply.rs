//! The reply schemas hosts answer under. Each lists the answers Rust accepts, every one with
//! exactly the fields it carries: a host whose answer leaves out a field that says nothing is
//! refused by its own validator, and returns a hollow answer the schema still admits.

use serde_json::{Value, json};

/// The answer `status` names, carrying each of `fields` and nothing else.
pub(in crate::commands) fn answer(status: &str, mut fields: Value) -> Value {
    fields["status"] = json!({"type":"string","enum":[status]});
    object(fields)
}

/// An object carrying each of `fields` and nothing else.
pub(in crate::commands) fn object(fields: Value) -> Value {
    let required = fields
        .as_object()
        .expect("reply fields are an object")
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    json!({"type":"object","additionalProperties":false,"properties":fields,"required":required})
}

/// Why an answer completes nothing.
pub(in crate::commands) fn reason() -> Value {
    json!({"type":"string","minLength":1})
}

/// A reply holding one of `answers` as `result`: a host's structured output is an object whose
/// own schema can offer no alternatives.
pub(in crate::commands) fn single(answers: Vec<Value>) -> Value {
    object(json!({"result":{"anyOf":answers}}))
}

/// A reply holding, as `field`, one of `answers` for each of its `count` subjects.
pub(in crate::commands) fn each(field: &str, answers: Vec<Value>, count: Option<usize>) -> Value {
    let mut list = json!({"type":"array","items":{"anyOf":answers}});
    if let Some(count) = count {
        list["minItems"] = count.into();
        list["maxItems"] = count.into();
    }
    object(json!({field:list}))
}
