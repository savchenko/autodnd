use serde::de::{Deserializer, SeqAccess, Visitor};
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};
use std::{fmt, io};

#[derive(Default)]
pub struct Snapshot {
    pub labels: BTreeSet<String>,
    pub inert_ids: HashSet<u32>,
}

impl Snapshot {
    fn record(&mut self, object: &Value) {
        if object["type"] != "PipeWire:Interface:Node" {
            return;
        }
        let info = &object["info"];
        let props = &info["props"];
        let Some(class) = props["media.class"].as_str() else {
            // A node created without a class may acquire one later.
            return;
        };
        let sink = &props["stream.capture.sink"];
        let monitor = sink == true
            || sink
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("true"));
        let binary = props["application.process.binary"].as_str();
        let kind = match class {
            "Stream/Input/Audio" => Some("audio"),
            "Stream/Input/Video" => Some("video"),
            _ => None,
        };
        let Some(kind) =
            kind.filter(|_| !monitor && !matches!(binary, Some("pavucontrol" | "pulsemon")))
        else {
            if let Some(id) = object["id"].as_u64().and_then(|n| u32::try_from(n).ok()) {
                self.inert_ids.insert(id);
            }
            return;
        };
        if info["state"] == "running" && props["media.name"] != "Peak detect" {
            let app = [
                "application.process.binary",
                "application.name",
                "node.name",
            ]
            .iter()
            .find_map(|key| props[key].as_str().filter(|s| !s.is_empty()))
            .unwrap_or("?");
            self.labels.insert(format!("{app} {kind} capture"));
        }
    }
}

struct Graph;

impl<'de> Visitor<'de> for Graph {
    type Value = Snapshot;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an array of PipeWire objects")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut objects: A) -> Result<Snapshot, A::Error> {
        let mut snapshot = Snapshot::default();
        while let Some(object) = objects.next_element::<Value>()? {
            snapshot.record(&object);
        }
        Ok(snapshot)
    }
}

pub fn read_snapshot(reader: impl io::Read) -> serde_json::Result<Snapshot> {
    let mut json = serde_json::Deserializer::from_reader(reader);
    let snapshot = json.deserialize_seq(Graph)?;
    json.end()?;
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn capture_filters_and_inert_ids() {
        let inputs = [
            (
                "Stream/Input/Audio",
                "running",
                json!({"application.name":"Call"}),
            ),
            ("Stream/Input/Video", "running", json!({"node.name":"Cam"})),
            ("Stream/Input/Audio", "idle", json!({})),
            (
                "Stream/Input/Audio",
                "running",
                json!({"stream.capture.sink":"TRUE"}),
            ),
            (
                "Stream/Input/Audio",
                "running",
                json!({"stream.capture.sink":true}),
            ),
            (
                "Stream/Input/Audio",
                "running",
                json!({"application.process.binary":"pulsemon"}),
            ),
            (
                "Stream/Input/Audio",
                "running",
                json!({"application.process.binary":"pavucontrol"}),
            ),
            (
                "Stream/Input/Audio",
                "running",
                json!({"media.name":"Peak detect"}),
            ),
            ("Audio/Sink", "running", json!({})),
            (
                "Stream/Input/Audio",
                "running",
                json!({"application.name":"Call"}),
            ),
            (
                "Stream/Input/Video",
                "running",
                json!({"application.name":5}),
            ),
        ];
        let mut objects = vec![
            Value::Null,
            json!({"type":"PipeWire:Interface:Client"}),
            json!({"type":"PipeWire:Interface:Node","id":99,"info":{"props":{}}}),
        ];
        for (id, (class, state, mut props)) in inputs.into_iter().enumerate() {
            props["media.class"] = json!(class);
            objects.push(json!({"type":"PipeWire:Interface:Node","id":id,"info":{"state":state,"props":props}}));
        }
        let raw = serde_json::to_vec(&objects).unwrap();
        let snapshot = read_snapshot(raw.as_slice()).unwrap();
        assert_eq!(
            snapshot.labels.into_iter().collect::<Vec<_>>(),
            ["? video capture", "Call audio capture", "Cam video capture"]
        );
        assert_eq!(snapshot.inert_ids, HashSet::from([3, 4, 5, 6, 8]));
    }

    #[test]
    fn rejects_partial_or_malformed_snapshots() {
        for raw in ["{}", "[{},", "[] garbage", "[{}][]"] {
            assert!(read_snapshot(raw.as_bytes()).is_err());
        }
    }
}
