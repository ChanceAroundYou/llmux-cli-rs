use super::*;

/// Summarize the translated Responses body without logging request contents.
pub(super) fn responses_body_shape(body: &Value) -> String {
    let Some(obj) = body.as_object() else {
        return "fields=<non-object>".to_string();
    };
    let mut fields: Vec<&str> = obj.keys().map(String::as_str).collect();
    fields.sort_unstable();
    let flag = |name: &str| if obj.contains_key(name) { "y" } else { "n" };
    let text_bytes = |value: Option<&Value>| -> usize {
        match value {
            Some(Value::String(text)) => text.len(),
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .map(str::len)
                .sum(),
            _ => 0,
        }
    };

    let mut input_types: BTreeMap<&str, usize> = BTreeMap::new();
    let mut input_text_bytes = 0usize;
    let mut input_items = 0usize;
    let mut input_content_types: BTreeMap<&str, usize> = BTreeMap::new();
    let mut function_call_ids = std::collections::BTreeSet::new();
    let mut seen_function_call_ids = std::collections::BTreeSet::new();
    let mut pending_function_call_ids = std::collections::BTreeSet::new();
    let mut output_call_ids = Vec::new();
    let mut function_call_names = std::collections::BTreeSet::new();
    let mut duplicate_function_call_ids = 0usize;
    let mut duplicate_function_call_outputs = 0usize;
    let mut outputs_before_function_call = 0usize;
    let mut max_pending_function_calls = 0usize;
    let mut max_function_arguments_bytes = 0usize;
    let mut total_function_arguments_bytes = 0usize;
    let mut max_function_output_bytes = 0usize;
    let mut total_function_output_bytes = 0usize;
    let mut max_tool_name_bytes = 0usize;
    let mut tool_names = std::collections::BTreeSet::new();
    let mut tool_schema_bytes = 0usize;
    let mut tool_description_bytes = 0usize;
    let mut tool_schema_keywords: BTreeMap<String, usize> = BTreeMap::new();
    fn count_schema_keywords(value: &Value, counts: &mut BTreeMap<String, usize>) {
        const KEYWORDS: &[&str] = &["$schema", "$ref", "$defs", "$id", "$anchor", "$dynamicRef", "$dynamicAnchor", "type", "properties", "required", "additionalProperties", "patternProperties", "propertyNames", "items", "prefixItems", "contains", "minContains", "maxContains", "unevaluatedItems", "unevaluatedProperties", "anyOf", "oneOf", "allOf", "not", "if", "then", "else", "dependentSchemas", "dependentRequired", "const", "enum", "format", "contentEncoding", "contentMediaType", "contentSchema", "title", "description", "default", "examples", "deprecated", "readOnly", "writeOnly", "nullable", "discriminator", "minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum", "multipleOf", "minLength", "maxLength", "pattern", "minItems", "maxItems", "uniqueItems", "minProperties", "maxProperties"];
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    if KEYWORDS.contains(&key.as_str()) {
                        *counts.entry(key.clone()).or_insert(0) += 1;
                    }
                    count_schema_keywords(child, counts);
                }
            }
            Value::Array(items) => for item in items { count_schema_keywords(item, counts); },
            _ => {}
        }
    }
    if let Some(items) = body.get("input").and_then(Value::as_array) {
        input_items = items.len();
        for item in items {
            let kind = item
                .get("type")
                .and_then(Value::as_str)
                .or_else(|| item.get("role").and_then(Value::as_str))
                .unwrap_or("-");
            *input_types.entry(kind).or_insert(0) += 1;
            match kind {
                "function_call" => {
                    if let Some(id) = item.get("call_id").and_then(Value::as_str) {
                        if !function_call_ids.insert(id) { duplicate_function_call_ids += 1; }
                        seen_function_call_ids.insert(id);
                        pending_function_call_ids.insert(id);
                    }
                    if let Some(name) = item.get("name").and_then(Value::as_str) { function_call_names.insert(name); }
                    let argument_bytes = item.get("arguments").and_then(Value::as_str).map(str::len).unwrap_or(0);
                    max_function_arguments_bytes = max_function_arguments_bytes.max(argument_bytes);
                    total_function_arguments_bytes += argument_bytes;
                    max_pending_function_calls = max_pending_function_calls.max(pending_function_call_ids.len());
                }
                "function_call_output" => if let Some(id) = item.get("call_id").and_then(Value::as_str) {
                    output_call_ids.push(id);
                    if !seen_function_call_ids.contains(id) {
                        outputs_before_function_call += 1;
                    } else if !pending_function_call_ids.remove(id) {
                        duplicate_function_call_outputs += 1;
                    }
                    let output_bytes = item.get("output").and_then(Value::as_str).map(str::len).unwrap_or(0);
                    max_function_output_bytes = max_function_output_bytes.max(output_bytes);
                    total_function_output_bytes += output_bytes;
                },
                _ => {}
            }
            if let Some(parts) = item.get("content").and_then(Value::as_array) {
                for part in parts {
                    let part_kind = part.get("type").and_then(Value::as_str).unwrap_or("-");
                    *input_content_types.entry(part_kind).or_insert(0) += 1;
                }
            }
            for key in ["text", "content"] {
                input_text_bytes += text_bytes(item.get(key));
            }
        }
    }
    let unmatched_tool_outputs = output_call_ids.iter().filter(|id| !function_call_ids.contains(**id)).count();
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        tool_schema_bytes = serde_json::to_vec(tools).map_or(0, |bytes| bytes.len());
        for tool in tools {
            if let Some(name) = tool.get("name").and_then(Value::as_str) {
                max_tool_name_bytes = max_tool_name_bytes.max(name.len());
                tool_names.insert(name);
            }
            tool_description_bytes += tool.get("description").and_then(Value::as_str).map(str::len).unwrap_or(0);
            if let Some(schema) = tool.get("parameters") {
                count_schema_keywords(schema, &mut tool_schema_keywords);
            }
        }
    }
    let undeclared_function_calls = function_call_names.difference(&tool_names).count();

    format!(
        "fields=[{}] request_bytes={} max_output_tokens={} stream={} stop={} instructions={} instructions_bytes={} reasoning_effort={} stream_options={} tools={} tool_schema_bytes={} tool_description_bytes={} max_tool_name_bytes={} tool_schema_keywords={:?} input_items={} input_text_bytes={} input_types={} input_content_types={:?} unmatched_tool_outputs={} outputs_before_function_call={} duplicate_function_call_ids={} duplicate_function_call_outputs={} max_pending_function_calls={} undeclared_function_calls={} max_function_arguments_bytes={} total_function_arguments_bytes={} max_function_output_bytes={} total_function_output_bytes={}",
        fields.join(","),
        serde_json::to_vec(body).map_or(0, |bytes| bytes.len()),
        body.get("max_output_tokens").and_then(Value::as_i64).map(|v| v.to_string()).unwrap_or_else(|| "-".to_string()),
        body.get("stream").and_then(Value::as_bool).map(|v| v.to_string()).unwrap_or_else(|| "-".to_string()),
        flag("stop"),
        flag("instructions"),
        text_bytes(body.get("instructions")),
        body.get("reasoning").and_then(|v| v.get("effort")).and_then(Value::as_str).unwrap_or("-"),
        flag("stream_options"),
        body.get("tools").and_then(Value::as_array).map_or(0, Vec::len),
        tool_schema_bytes,
        tool_description_bytes,
        max_tool_name_bytes,
        tool_schema_keywords,
        input_items,
        input_text_bytes,
        input_types.iter().map(|(kind, count)| format!("{kind}={count}")).collect::<Vec<_>>().join(","),
        input_content_types,
        unmatched_tool_outputs,
        outputs_before_function_call,
        duplicate_function_call_ids,
        duplicate_function_call_outputs,
        max_pending_function_calls,
        undeclared_function_calls,
        max_function_arguments_bytes,
        total_function_arguments_bytes,
        max_function_output_bytes,
        total_function_output_bytes,
    )
}
