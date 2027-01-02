use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer};
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    Rule,
    Global,
    Direct,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rule => "rule",
            Self::Global => "global",
            Self::Direct => "direct",
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Rule => "Rule",
            Self::Global => "Global",
            Self::Direct => "Direct",
        })
    }
}

impl FromStr for Mode {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "rule" => Ok(Self::Rule),
            "global" => Ok(Self::Global),
            "direct" => Ok(Self::Direct),
            _ => Err(()),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Group {
    pub name: String,
    pub kind: String,
    pub nodes: Vec<Node>,
    pub current: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Node {
    pub name: String,
    pub kind: String,
    pub delay: Option<u64>,
}

impl Node {
    pub fn is_group(&self) -> bool {
        is_group_kind(&self.kind)
    }

    pub fn is_builtin(&self) -> bool {
        ["direct", "block", "reject", "dns", "pass", "compatible"]
            .iter()
            .any(|kind| self.kind.eq_ignore_ascii_case(kind))
    }
}

fn is_group_kind(kind: &str) -> bool {
    [
        "selector",
        "urltest",
        "fallback",
        "loadbalance",
        "load-balance",
        "group",
    ]
    .iter()
    .any(|name| kind.eq_ignore_ascii_case(name))
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
pub struct Traffic {
    pub up: u64,
    pub down: u64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Connections {
    pub upload_total: u64,
    pub download_total: u64,
    #[serde(deserialize_with = "null_default")]
    pub connections: Vec<Connection>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Connection {
    pub id: String,
    pub metadata: Metadata,
    pub upload: u64,
    pub download: u64,
    #[serde(rename = "start", deserialize_with = "parse_start")]
    pub started: Option<OffsetDateTime>,
    #[serde(deserialize_with = "null_default")]
    pub chains: Vec<String>,
    pub rule: String,
    pub rule_payload: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Metadata {
    pub network: String,
    #[serde(deserialize_with = "null_default")]
    pub host: String,
    #[serde(
        alias = "sniffedHost",
        alias = "sniffedDomain",
        alias = "sniffDomain",
        deserialize_with = "null_default"
    )]
    pub sniff_host: String,
    #[serde(
        rename = "destinationIP",
        alias = "destinationIp",
        deserialize_with = "null_default"
    )]
    pub destination_ip: String,
    #[serde(deserialize_with = "string_or_number")]
    pub destination_port: String,
    #[serde(
        rename = "sourceIP",
        alias = "sourceIp",
        deserialize_with = "null_default"
    )]
    pub source_ip: String,
    #[serde(deserialize_with = "string_or_number")]
    pub source_port: String,
    #[serde(deserialize_with = "null_default")]
    pub process: String,
    #[serde(deserialize_with = "null_default")]
    pub process_path: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct Log {
    #[serde(rename = "type")]
    pub level: String,
    pub payload: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct Rule {
    #[serde(rename = "type")]
    pub kind: String,
    pub payload: String,
    pub proxy: String,
}

#[derive(Deserialize)]
pub(super) struct RulesResponse {
    #[serde(deserialize_with = "null_default")]
    pub rules: Vec<Rule>,
}

#[derive(Deserialize)]
pub(super) struct ConfigResponse {
    pub mode: String,
}

#[derive(Deserialize)]
pub(super) struct DelayResponse {
    pub delay: u64,
}

#[derive(Deserialize)]
pub(super) struct MemoryResponse {
    pub inuse: u64,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Proxy {
    #[serde(rename = "type")]
    kind: String,
    now: String,
    #[serde(deserialize_with = "null_default")]
    all: Vec<String>,
    #[serde(deserialize_with = "null_default")]
    history: Vec<DelayResponse>,
}

#[derive(Deserialize)]
pub(super) struct ProxiesResponse {
    // Local policy and node ordering from the kernel is useful for the default sort.
    #[serde(deserialize_with = "ordered_proxies")]
    proxies: Vec<(String, Proxy)>,
}

impl ProxiesResponse {
    pub(super) fn into_groups(self) -> Vec<Group> {
        use std::collections::HashMap;

        let lookup: HashMap<_, _> = self
            .proxies
            .iter()
            .map(|(name, proxy)| (name.as_str(), proxy))
            .collect();

        let mut groups: Vec<_> = self
            .proxies
            .iter()
            .filter(|(_, proxy)| is_group_kind(&proxy.kind))
            .map(|(name, proxy)| Group {
                name: name.clone(),
                kind: proxy.kind.clone(),
                current: proxy.now.clone(),
                nodes: proxy
                    .all
                    .iter()
                    .map(|name| {
                        let info = lookup.get(name.as_str());
                        Node {
                            name: name.clone(),
                            kind: info.map(|proxy| proxy.kind.clone()).unwrap_or_default(),
                            delay: info.and_then(|proxy| proxy.history.last().map(|h| h.delay)),
                        }
                    })
                    .collect(),
            })
            .collect();

        if let Some(index) = groups
            .iter()
            .position(|group| group.name.eq_ignore_ascii_case("proxy"))
        {
            let proxy = groups.remove(index);
            groups.insert(0, proxy);
        }
        groups
    }
}

fn ordered_proxies<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<(String, Proxy)>, D::Error> {
    struct Ordered;

    impl<'de> serde::de::Visitor<'de> for Ordered {
        type Value = Vec<(String, Proxy)>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a mapping of outbound names to objects")
        }

        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> Result<Self::Value, M::Error> {
            let mut proxies = Vec::new();
            while let Some(entry) = map.next_entry()? {
                proxies.push(entry);
            }
            Ok(proxies)
        }
    }

    d.deserialize_map(Ordered)
}

fn null_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

fn parse_start<'de, D: Deserializer<'de>>(d: D) -> Result<Option<OffsetDateTime>, D::Error> {
    Ok(Option::<String>::deserialize(d)?
        .and_then(|text| OffsetDateTime::parse(&text, &Rfc3339).ok()))
}

fn string_or_number<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    match Value::deserialize(d)? {
        Value::String(value) => Ok(value),
        Value::Number(value) => Ok(value.to_string()),
        Value::Null => Ok(String::new()),
        _ => Err(serde::de::Error::custom("expected a string or number")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_level_proxy_group_is_listed_first() {
        let data = r#"{"proxies":{
            "subscription": {"type":"Selector","now":"node","all":["node"]},
            "proxy": {"type":"Selector","now":"subscription","all":["subscription"]},
            "node": {"type":"VLESS","history":null}
        }}"#;

        let groups = serde_json::from_str::<ProxiesResponse>(data)
            .unwrap()
            .into_groups();
        assert_eq!(
            groups
                .iter()
                .map(|group| group.name.as_str())
                .collect::<Vec<_>>(),
            ["proxy", "subscription"]
        );
    }

    #[test]
    fn proxies_keep_group_and_member_order_and_use_latest_history() {
        let data = r#"{"proxies":{
            "GLOBAL":{"type":"Fallback","now":"choice","all":["choice"]},
            "choice":{"type":"Selector","now":"z","all":["z","a","missing"]},
            "z":{"type":"Direct","history":[{"delay":30},{"delay":18}]},
            "a":{"type":"VLESS","history":null},
            "auto":{"type":"URLTest","all":["a","z"]}
        }}"#;
        let groups = serde_json::from_str::<ProxiesResponse>(data)
            .unwrap()
            .into_groups();
        assert_eq!(
            groups
                .iter()
                .map(|group| group.name.as_str())
                .collect::<Vec<_>>(),
            ["GLOBAL", "choice", "auto"]
        );
        assert_eq!(groups[1].current, "z");
        assert_eq!(
            groups[1]
                .nodes
                .iter()
                .map(|node| node.name.as_str())
                .collect::<Vec<_>>(),
            ["z", "a", "missing"]
        );
        assert_eq!(groups[1].nodes[0].delay, Some(18));
        assert_eq!(groups[1].nodes[1].kind, "VLESS");
        assert_eq!(groups[1].nodes[2].delay, None);
    }

    #[test]
    fn connections_support_wire_fields_fractional_timestamp_and_null_arrays() {
        let data = r#"{"downloadTotal":88,"uploadTotal":22,"connections":[{
            "id":"one","metadata":{"host":"localhost","network":"tcp","destinationPort":8080,"destinationIP":"127.0.0.1"},
            "upload":22,"download":88,"start":"2026-12-19T10:05:06.123Z",
            "chains":["direct"],"rule":"final","rulePayload":"domain"
        }]}"#;
        let connections: Connections = serde_json::from_str(data).unwrap();
        assert_eq!(
            (connections.upload_total, connections.download_total),
            (22, 88)
        );
        let connection = &connections.connections[0];
        assert_eq!(connection.metadata.destination_port, "8080");
        assert_eq!(connection.metadata.destination_ip, "127.0.0.1");
        assert_eq!(connection.started.unwrap().millisecond(), 123);
        assert_eq!(connection.chains, ["direct"]);
        assert!(
            serde_json::from_str::<Connections>(r#"{"connections":null}"#)
                .unwrap()
                .connections
                .is_empty()
        );
    }

    #[test]
    fn connections_deserialize_optional_diagnostic_metadata() {
        let metadata: Metadata = serde_json::from_str(
            r#"{
            "host":null,"sniffedHost":"example.test",
            "sourceIP":"fd00::123","sourcePort":5678,
            "destinationIp":"192.0.2.1","destinationPort":"443",
            "process":"browser","processPath":"/usr/bin/browser"
        }"#,
        )
        .unwrap();
        assert_eq!(metadata.sniff_host, "example.test");
        assert_eq!(metadata.source_ip, "fd00::123");
        assert_eq!(metadata.source_port, "5678");
        assert_eq!(metadata.process_path, "/usr/bin/browser");
        assert_eq!(metadata.destination_port, "443");
        assert!(metadata.host.is_empty());
    }

    #[test]
    fn mode_accepts_kernel_case_and_serializes_protocol_case() {
        let mode: Mode = "GLOBAL".parse().unwrap();
        assert_eq!(mode, Mode::Global);
        assert_eq!(mode.as_str(), "global");
        assert!("unknown".parse::<Mode>().is_err());
    }
}
