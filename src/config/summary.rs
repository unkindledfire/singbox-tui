//! Small, display-only projections of a parsed configuration. Never send the
//! whole config, rule-set download URLs, or controller credentials to the UI.
use serde_json::Value;
use std::net::{IpAddr, SocketAddr};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Controller {
    pub address: String,
    pub loopback: bool,
    pub authenticated: bool,
}

pub fn controller(config: &Value) -> Option<Controller> {
    let api = config.pointer("/experimental/clash_api")?;
    let address = api["external_controller"].as_str()?;
    let (host, port) = address.rsplit_once(':')?;
    port.parse::<u16>().ok()?;
    let loopback = if let Ok(addr) = address.parse::<SocketAddr>() {
        addr.ip().is_loopback()
    } else {
        if !host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-".contains(&c))
        {
            return None;
        }
        host.eq_ignore_ascii_case("localhost")
    };
    Some(Controller {
        address: address.into(),
        loopback,
        authenticated: api["secret"].as_str().is_some_and(|s| !s.is_empty()),
    })
}

#[derive(Debug)]
pub struct RunningSummary {
    pub port: Option<u16>,
    pub lan: Option<bool>,
    pub routes: Vec<String>,
}

impl RunningSummary {
    pub fn from_config(config: &Value) -> Self {
        let mixed = config["inbounds"]
            .as_array()
            .and_then(|items| items.iter().find(|i| i["type"] == "mixed"));
        let port = mixed.and_then(|i| u16::try_from(i["listen_port"].as_u64()?).ok());
        let lan = mixed.and_then(|i| match i["listen"].as_str() {
            None | Some("") => Some(true),
            Some(host) => host.parse::<IpAddr>().ok().map(|ip| !ip.is_loopback()),
        });
        let route = &config["route"];
        let rules = route["rules"].as_array().map_or(&[][..], Vec::as_slice);
        let mut routes = vec![format!("Rules ({})", rules.len())];
        for (idx, rule) in rules.iter().enumerate() {
            append_rule(&mut routes, rule, &(idx + 1).to_string());
        }
        let sets = route["rule_set"].as_array().map_or(&[][..], Vec::as_slice);
        routes.push(format!("Rule Sets ({})", sets.len()));
        for item in sets {
            let kind = match item["type"].as_str() {
                Some("remote") => "Remote · load unknown",
                Some("local") => "Local · load unknown",
                Some("inline") => "Inline",
                _ => "Unknown",
            };
            routes.push(format!(
                "  {}  ·  {kind}",
                item["tag"].as_str().unwrap_or("—")
            ));
        }
        let final_tag = route["final"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("implicit (not specified)");
        routes.push(format!("final → {final_tag}"));
        Self { port, lan, routes }
    }
}

fn append_rule(rows: &mut Vec<String>, rule: &Value, index: &str) {
    let mut conditions = vec![];
    if let Some(obj) = rule.as_object() {
        for (key, value) in obj {
            match key.as_str() {
                "rules" | "type" | "action" | "outbound" => continue,
                "mode" => conditions.push(value.as_str().unwrap_or("?").to_uppercase()),
                "clash_mode"
                | "inbound"
                | "network"
                | "protocol"
                | "domain"
                | "domain_suffix"
                | "domain_keyword"
                | "domain_regex"
                | "ip_cidr"
                | "source_ip_cidr"
                | "ip_is_private"
                | "source_ip_is_private"
                | "port"
                | "port_range"
                | "source_port"
                | "source_port_range"
                | "rule_set"
                | "process_name"
                | "package_name"
                | "ip_version"
                | "invert"
                | "geoip"
                | "geosite"
                | "server"
                | "method"
                | "process_path"
                | "auth_user" => {
                    let text = value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_owned);
                    conditions.push(format!("{key}={text}"));
                }
                // Unknown extensions can carry credentials. Show only their names.
                _ => conditions.push(key.clone()),
            }
        }
    }
    let action = rule["action"].as_str().unwrap_or("route");
    let outcome = match (action, rule["outbound"].as_str()) {
        ("route", Some(tag)) => tag.to_string(),
        (_, Some(tag)) => format!("{action} · {tag}"),
        _ if index.contains('.') => "condition".into(),
        _ => action.into(),
    };
    let condition = if conditions.is_empty() {
        "any".into()
    } else {
        conditions.join(" · ")
    };
    rows.push(format!("  {index}  {condition} → {outcome}"));
    if let Some(children) = rule["rules"].as_array() {
        for (idx, child) in children.iter().enumerate() {
            append_rule(rows, child, &format!("{index}.{}", idx + 1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn actual_route_order_and_bindings_without_credentials() {
        let config = json!({
            "experimental":{"clash_api":{"external_controller":"[::1]:9090","secret":"private-data"}},
            "inbounds":[{"type":"mixed","listen":"192.168.0.1","listen_port":2080}],
            "route":{"rules":[{"clash_mode":"Direct","outbound":"direct"},
                {"type":"logical","mode":"and","rules":[{"rule_set":"office"},{"network":"tcp"}],"action":"reject"}],
                "rule_set":[{"type":"remote","tag":"office","url":"https://private-data"},{"type":"local","tag":"localset"}],
                "final":"proxy"}
        });
        let summary = RunningSummary::from_config(&config);
        assert_eq!((summary.port, summary.lan), (Some(2080), Some(true)));
        let rows = summary.routes.join("\n");
        for s in [
            "1  clash_mode=Direct → direct",
            "2  AND → reject",
            "2.1  rule_set=office",
            "Remote",
            "Local",
            "final → proxy",
        ] {
            assert!(rows.contains(s), "{rows}");
        }
        assert!(!rows.contains("private-data"));
        let api = controller(&config).unwrap();
        assert!(api.loopback && api.authenticated);
        assert!(!format!("{api:?}").contains("private-data"));
        let external = controller(
            &json!({"experimental":{"clash_api":{"external_controller":"0.0.0.0:8080"}}}),
        )
        .unwrap();
        assert!(!external.loopback && !external.authenticated);
        assert!(controller(&json!({})).is_none());
    }
}
