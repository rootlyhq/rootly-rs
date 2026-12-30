use std::fs;
use std::path::Path;

/// Remove enums with operator values like `!=`, `>=`, `<=`, `=`
/// that can't become valid Rust identifiers.
/// Also remove ALL string enums from schemas — the API frequently returns
/// values not in the spec, and strict enum deserialization rejects them.
fn sanitize_enums(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::Array(variants)) = map.get("enum") {
                let all_strings = variants.iter().all(|v| v.is_string());
                if all_strings {
                    map.remove("enum");
                    // Don't return — continue processing nested objects
                }
            }
            for v in map.values_mut() {
                sanitize_enums(v);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr.iter_mut() {
                sanitize_enums(v);
            }
        }
        _ => {}
    }
}

/// Strip 4xx/5xx/default error responses — Progenitor panics on multiple
/// response types. We handle errors in the hand-written client wrapper.
fn strip_error_responses(spec: &mut serde_json::Value) {
    let paths = match spec.get_mut("paths") {
        Some(serde_json::Value::Object(p)) => p,
        _ => return,
    };

    for (_path, methods) in paths.iter_mut() {
        let methods = match methods.as_object_mut() {
            Some(m) => m,
            None => continue,
        };

        for method in &["get", "post", "put", "patch", "delete"] {
            let op = match methods.get_mut(*method) {
                Some(serde_json::Value::Object(o)) => o,
                _ => continue,
            };

            let responses = match op.get_mut("responses") {
                Some(serde_json::Value::Object(r)) => r,
                _ => continue,
            };

            let error_codes: Vec<String> = responses
                .keys()
                .filter(|code| code.starts_with('4') || code.starts_with('5') || *code == "default")
                .cloned()
                .collect();

            for code in error_codes {
                responses.remove(&code);
            }

            // Same panic when success responses mix a typed body with an
            // empty one (e.g. 200 + 204). Keep the typed responses; the
            // bodyless status then surfaces as `Error::UnexpectedResponse`.
            let has_body = |r: &serde_json::Value| {
                r.get("content")
                    .and_then(|c| c.as_object())
                    .is_some_and(|c| !c.is_empty())
            };
            if responses.values().any(has_body) {
                responses.retain(|_, r| has_body(r));
            }
        }
    }
}

/// Strip `default` values from nullable fields — typify can't render defaults
/// for Option types (e.g. `default: false` on `nullable: true` boolean).
fn strip_nullable_defaults(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            if map.get("nullable") == Some(&serde_json::Value::Bool(true)) {
                map.remove("default");
            }
            for v in map.values_mut() {
                strip_nullable_defaults(v);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr.iter_mut() {
                strip_nullable_defaults(v);
            }
        }
        _ => {}
    }
}

/// Simplify path parameter schemas that use `anyOf` (e.g. UUID-or-slug)
/// to plain `type: string`. Progenitor generates complex types for `anyOf`
/// which triggers an assertion failure in Builder mode.
fn simplify_path_params(spec: &mut serde_json::Value) {
    let paths = match spec.get_mut("paths") {
        Some(serde_json::Value::Object(p)) => p,
        _ => return,
    };

    for (_path, methods) in paths.iter_mut() {
        let methods = match methods.as_object_mut() {
            Some(m) => m,
            None => continue,
        };

        // Path-level parameters
        if let Some(serde_json::Value::Array(params)) = methods.get_mut("parameters") {
            for param in params.iter_mut() {
                simplify_if_path_param(param);
            }
        }

        // Operation-level parameters
        for method in &["get", "post", "put", "patch", "delete"] {
            let op = match methods.get_mut(*method) {
                Some(serde_json::Value::Object(o)) => o,
                _ => continue,
            };

            if let Some(serde_json::Value::Array(params)) = op.get_mut("parameters") {
                for param in params.iter_mut() {
                    simplify_if_path_param(param);
                }
            }
        }
    }
}

fn simplify_if_path_param(param: &mut serde_json::Value) {
    let map = match param.as_object_mut() {
        Some(m) => m,
        None => return,
    };

    if map.get("in") != Some(&serde_json::Value::String("path".to_string())) {
        return;
    }

    if let Some(schema) = map.get_mut("schema") {
        if schema.get("anyOf").is_some() || schema.get("oneOf").is_some() {
            *schema = serde_json::json!({"type": "string"});
        }
    }
}

/// Drop query parameters using `style: deepObject` (e.g.
/// `filter[alert_fields][region]=...`). Progenitor rejects the whole spec on
/// them, so these filters are not available through the generated client.
fn strip_deep_object_params(spec: &mut serde_json::Value) {
    let paths = match spec.get_mut("paths") {
        Some(serde_json::Value::Object(p)) => p,
        _ => return,
    };

    let is_deep_object =
        |p: &serde_json::Value| p.get("style").and_then(|s| s.as_str()) == Some("deepObject");

    for (_path, methods) in paths.iter_mut() {
        let methods = match methods.as_object_mut() {
            Some(m) => m,
            None => continue,
        };

        if let Some(serde_json::Value::Array(params)) = methods.get_mut("parameters") {
            params.retain(|p| !is_deep_object(p));
        }

        for method in &["get", "post", "put", "patch", "delete"] {
            if let Some(serde_json::Value::Array(params)) = methods
                .get_mut(*method)
                .and_then(|op| op.get_mut("parameters"))
            {
                params.retain(|p| !is_deep_object(p));
            }
        }
    }
}

/// Progenitor requires every operation to have an ID, but the upstream spec
/// occasionally omits one. Generate a stable ID from the HTTP method and path.
fn add_missing_operation_ids(spec: &mut serde_json::Value) {
    let paths = match spec.get_mut("paths") {
        Some(serde_json::Value::Object(paths)) => paths,
        _ => return,
    };

    for (path, methods) in paths.iter_mut() {
        let methods = match methods.as_object_mut() {
            Some(methods) => methods,
            None => continue,
        };

        for method in ["get", "post", "put", "patch", "delete"] {
            let operation = match methods
                .get_mut(method)
                .and_then(|value| value.as_object_mut())
            {
                Some(operation) => operation,
                None => continue,
            };

            operation
                .entry("operationId")
                .or_insert_with(|| serde_json::Value::String(operation_id(method, path)));
        }
    }
}

fn operation_id(method: &str, path: &str) -> String {
    let mut id = method.to_owned();

    for character in path.chars() {
        if character.is_ascii_alphanumeric() {
            id.push(character.to_ascii_lowercase());
        } else if !id.ends_with('_') {
            id.push('_');
        }
    }

    id.trim_end_matches('_').to_owned()
}

fn main() {
    let spec_path = Path::new("spec/swagger.json");
    if !spec_path.exists() {
        eprintln!("Error: spec/swagger.json not found. Run `make fetch-spec` first.");
        std::process::exit(1);
    }

    let spec_str = fs::read_to_string(spec_path).expect("failed to read spec file");
    let mut spec_value: serde_json::Value =
        serde_json::from_str(&spec_str).expect("failed to parse spec as JSON");

    sanitize_enums(&mut spec_value);
    strip_error_responses(&mut spec_value);
    strip_nullable_defaults(&mut spec_value);
    simplify_path_params(&mut spec_value);
    strip_deep_object_params(&mut spec_value);
    add_missing_operation_ids(&mut spec_value);

    let spec: openapiv3::OpenAPI =
        serde_json::from_value(spec_value).expect("failed to parse spec as OpenAPI");

    let mut settings = progenitor::GenerationSettings::default();
    settings.with_interface(progenitor::InterfaceStyle::Builder);
    settings.with_tag(progenitor::TagStyle::Merged);

    let generator = progenitor::Generator::build(&settings, &spec)
        .expect("failed to build generator from spec");

    let tokens = generator.generate_sdk().into_stream();

    let ast = syn::parse2(tokens).expect("failed to parse generated tokens");
    let code = prettyplease::unparse(&ast);

    // Strip deny_unknown_fields — the API returns fields not in the OpenAPI spec
    let code = code.replace("#[serde(deny_unknown_fields)]\n", "").replace(
        "#[serde(untagged, deny_unknown_fields)]",
        "#[serde(untagged)]",
    );

    let output_path = Path::new("src/generated.rs");
    fs::write(output_path, &code).expect("failed to write generated.rs");

    println!(
        "Generated {} bytes to {}",
        code.len(),
        output_path.display()
    );
}
