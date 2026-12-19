use std::collections::HashSet;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose};
use serde_json::Value;

use super::{MAX_BODY, uri, yaml};

const MAX_NODES: usize = 10_000;

pub(super) fn parse(input: &str) -> Result<Vec<Value>> {
    ensure!(
        input.len() <= MAX_BODY,
        "subscription exceeds the size limit"
    );
    let input = input.trim().trim_start_matches('\u{feff}').trim();
    ensure!(!input.is_empty(), "subscription is empty");
    let mut nodes = if input.starts_with(['{', '[']) {
        match serde_json::from_str(input) {
            Ok(value) => native(value)?,
            Err(_) => yaml::parse(input)?,
        }
    } else if input.contains("://") && looks_like_uri_list(input) {
        uri_list(input)?
    } else if let Ok(decoded) = decode(input) {
        let decoded = std::str::from_utf8(&decoded).context("decoded subscription is not UTF-8")?;
        uri_list(decoded.trim().trim_start_matches('\u{feff}'))?
    } else {
        yaml::parse(input)?
    };
    ensure!(
        !nodes.is_empty(),
        "subscription does not contain any outbounds"
    );
    ensure!(
        nodes.len() <= MAX_NODES,
        "subscription exceeds the outbound count limit"
    );
    normalize_tags(&mut nodes)?;
    Ok(nodes)
}

fn normalize_tags(nodes: &mut [Value]) -> Result<()> {
    let mut tags: HashSet<String> = nodes
        .iter()
        .filter_map(|node| node["tag"].as_str())
        .filter(|tag| !tag.is_empty())
        .map(str::to_owned)
        .collect();
    for (index, node) in nodes.iter_mut().enumerate() {
        let object = node
            .as_object_mut()
            .context("outbound is not a JSON object")?;
        let kind = object
            .get("type")
            .and_then(Value::as_str)
            .filter(|kind| !kind.is_empty())
            .context("outbound has no type")?;
        if object
            .get("tag")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            let tag = (index + 1..)
                .map(|suffix| format!("{kind}-{suffix}"))
                .find(|tag| tags.insert(tag.clone()))
                .context("could not assign an outbound tag")?;
            object.insert("tag".to_owned(), tag.into());
        }
    }
    Ok(())
}

fn looks_like_uri_list(input: &str) -> bool {
    input
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .is_some_and(|line| {
            line.split_once("://").is_some_and(|(scheme, _)| {
                scheme
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'+')
            })
        })
}

fn native(value: Value) -> Result<Vec<Value>> {
    match value {
        Value::Array(nodes) => Ok(nodes),
        Value::Object(object) if object.contains_key("type") => Ok(vec![Value::Object(object)]),
        Value::Object(mut object) => match object.remove("outbounds") {
            Some(Value::Array(nodes)) => Ok(nodes),
            _ => bail!("JSON config has no outbounds array"),
        },
        _ => bail!("expected a JSON outbound, array, or config"),
    }
}

fn uri_list(input: &str) -> Result<Vec<Value>> {
    input
        .lines()
        .enumerate()
        .filter_map(|(line, input)| {
            let input = input.trim();
            if input.is_empty() || input.starts_with('#') {
                return None;
            }
            Some(
                uri::parse(input)
                    .with_context(|| format!("invalid outbound URI on line {}", line + 1)),
            )
        })
        .take(MAX_NODES + 1)
        .collect()
}

pub(super) fn decode(input: &str) -> Result<Vec<u8>> {
    let packed: Vec<_> = input
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    [
        &general_purpose::STANDARD,
        &general_purpose::STANDARD_NO_PAD,
        &general_purpose::URL_SAFE,
        &general_purpose::URL_SAFE_NO_PAD,
    ]
    .into_iter()
    .find_map(|engine| engine.decode(&packed).ok())
    .context("invalid Base64")
}
