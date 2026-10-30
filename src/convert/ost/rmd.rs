//! `rmd.ostxml`, the metadata file of an Endrov OST 3.x recording.
//!
//! The file is an object tree: `<ost>` holds objects (`imageset`, `nuclineage`,
//! ...), each with a `<data>` block and an optional `<_ostchild>` of nested
//! objects. Image data belongs to `channel` objects, whose `ostblobid` names the
//! directory of slices. Only what conversion needs is interpreted; the file
//! itself is copied next to the images unchanged.
use std::collections::BTreeMap;

use serde_json::{Map, Value};

#[derive(Debug, Clone, Default)]
pub struct OstMetadata {
    pub version: Option<String>,
    /// Every channel, in document order.
    pub channels: Vec<OstChannel>,
    /// Non-image objects (lineages, annotations, ...), for provenance.
    pub objects: Vec<OstObject>,
    /// The enclosing imageset's `<data>` of the first channel's imageset.
    pub imageset: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OstObject {
    pub kind: String,
    pub id: Option<String>,
    /// Ids of the enclosing objects, outermost first.
    pub parents: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct OstChannel {
    pub id: String,
    pub imageset: Option<String>,
    /// The slice directory, relative to the `.ost` root.
    pub blob_id: Option<String>,
    /// Channel `<data>` values except `<frame>` entries, by tag name.
    pub data: Map<String, Value>,
    /// `<frame frame="ID">` values, by frame id.
    pub frames: BTreeMap<i64, Map<String, Value>>,
}

impl OstChannel {
    /// A positive finite `<data>` number.
    pub fn number(&self, key: &str) -> Option<f64> {
        number(self.data.get(key)?).filter(|value| value.is_finite() && *value > 0.0)
    }

    /// A finite `<data>` number, zero included (displacements).
    pub fn finite(&self, key: &str) -> Option<f64> {
        number(self.data.get(key)?).filter(|value| value.is_finite())
    }
}

/// A JSON number, or the first number of a repeated tag.
fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        Value::Array(values) => values.first().and_then(number),
        _ => None,
    }
}

pub fn parse(xml: &str) -> anyhow::Result<OstMetadata> {
    let document = roxmltree::Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        },
    )?;
    let root = document.root_element();
    if root.tag_name().name() != "ost" {
        anyhow::bail!(
            "rmd.ostxml root is <{}>, expected <ost>",
            root.tag_name().name()
        );
    }
    let mut metadata = OstMetadata {
        version: root.attribute("version").map(str::to_owned),
        ..Default::default()
    };
    let mut parents = Vec::new();
    for object in root.children().filter(roxmltree::Node::is_element) {
        visit_object(object, &mut parents, None, &mut metadata);
    }
    Ok(metadata)
}

fn visit_object(
    node: roxmltree::Node,
    parents: &mut Vec<String>,
    imageset: Option<(&str, Map<String, Value>)>,
    metadata: &mut OstMetadata,
) {
    let kind = node.tag_name().name().to_owned();
    let id = node.attribute("id").map(str::to_owned);
    let data = node
        .children()
        .find(|child| child.has_tag_name("data"))
        .map(|data| data_values(data, kind == "channel"))
        .unwrap_or_default();
    let mut current_imageset = imageset.map(|(id, data)| (id.to_owned(), data));
    match kind.as_str() {
        "channel" => {
            let (values, frames) = data;
            if metadata.channels.is_empty() {
                if let Some((_, data)) = &current_imageset {
                    metadata.imageset = data.clone();
                }
            }
            metadata.channels.push(OstChannel {
                id: id
                    .clone()
                    .unwrap_or_else(|| format!("channel{}", metadata.channels.len())),
                imageset: current_imageset.as_ref().map(|(id, _)| id.clone()),
                blob_id: node.attribute("ostblobid").map(str::to_owned),
                data: values,
                frames,
            });
        }
        "imageset" => {
            current_imageset = Some((id.clone().unwrap_or_default(), data.0));
        }
        _ => metadata.objects.push(OstObject {
            kind: kind.clone(),
            id: id.clone(),
            parents: parents.clone(),
        }),
    }
    let Some(children) = node
        .children()
        .find(|child| child.has_tag_name("_ostchild"))
    else {
        return;
    };
    parents.push(id.unwrap_or(kind));
    for child in children.children().filter(roxmltree::Node::is_element) {
        visit_object(
            child,
            parents,
            current_imageset
                .as_ref()
                .map(|(id, data)| (id.as_str(), data.clone())),
            metadata,
        );
    }
    parents.pop();
}

type DataValues = (Map<String, Value>, BTreeMap<i64, Map<String, Value>>);

/// Leaf `<data>` children as values. A repeated tag keeps one value when every
/// copy agrees, else all of them in order. Elements with children or
/// attributes (`<tag name=..>`, annotation records) keep their attributes and
/// leaf children as an object; repeats are kept as arrays.
fn data_values(data: roxmltree::Node, channel: bool) -> DataValues {
    let mut values = Map::new();
    let mut frames = BTreeMap::new();
    for child in data.children().filter(roxmltree::Node::is_element) {
        let name = child.tag_name().name();
        if channel && name == "frame" {
            if let Some(frame) = child
                .attribute("frame")
                .and_then(|frame| frame.trim().parse::<i64>().ok())
            {
                let (entry, _) = data_values(child, false);
                frames.entry(frame).or_insert_with(Map::new).extend(entry);
            }
            continue;
        }
        insert_repeated(&mut values, name, element_value(child));
    }
    (values, frames)
}

fn element_value(node: roxmltree::Node) -> Value {
    let has_elements = node.children().any(|child| child.is_element());
    if !has_elements && node.attributes().len() == 0 {
        return scalar(node.text().unwrap_or("").trim());
    }
    let mut object = Map::new();
    for attribute in node.attributes() {
        object.insert(attribute.name().to_owned(), scalar(attribute.value()));
    }
    for child in node.children().filter(roxmltree::Node::is_element) {
        insert_repeated(&mut object, child.tag_name().name(), element_value(child));
    }
    if !has_elements {
        if let Some(text) = node.text().map(str::trim).filter(|text| !text.is_empty()) {
            object.insert("text".into(), scalar(text));
        }
    }
    Value::Object(object)
}

fn insert_repeated(values: &mut Map<String, Value>, name: &str, value: Value) {
    match values.get_mut(name) {
        None => {
            values.insert(name.to_owned(), value);
        }
        Some(existing) if *existing == value => {}
        Some(Value::Array(list)) if list.first().is_some_and(|first| !first.is_array()) => {
            if !list.contains(&value) || !value.is_object() {
                list.push(value);
            }
        }
        Some(existing) => {
            let first = existing.take();
            *existing = Value::Array(vec![first, value]);
        }
    }
}

/// Numbers become JSON numbers; everything else stays text. The original
/// spelling is preserved in the copied `rmd.ostxml`.
fn scalar(text: &str) -> Value {
    // Zero-padded ids such as frame directory names are labels, not numbers.
    let digits = text.trim_start_matches('-');
    if digits.len() > 1 && digits.starts_with('0') && digits.as_bytes()[1].is_ascii_digit() {
        return Value::String(text.to_owned());
    }
    if let Ok(integer) = text.parse::<i64>() {
        return Value::from(integer);
    }
    match text.parse::<f64>() {
        Ok(value) if value.is_finite() && text.chars().any(|c| c.is_ascii_digit()) => {
            Value::from(value)
        }
        _ => Value::String(text.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<ost version="3.3">
  <imageset id="im">
    <data>
      <sampleID>X1</sampleID>
      <tag name="4d" />
      <tag name="good" />
    </data>
    <_ostchild>
      <channel id="DIC" ostblobid="blob-chDIC">
        <data>
          <resX>0.1294</resX>
          <comression>100</comression>
          <comression>100</comression>
          <dispZ>0</dispZ>
          <controller_power>d</controller_power>
          <frame frame="10040"><timestamp>1188755585</timestamp><exposuretime>35</exposuretime></frame>
          <frame frame="10000"><timestamp>1188755541</timestamp><temperature1>20.5</temperature1></frame>
        </data>
      </channel>
      <channel id="GFP" ostblobid="blob-chGFP">
        <data><resX>0.2588</resX><binning>2</binning><binning>4</binning></data>
        <_ostchild><nuclineage id="lin"><data><nuc name="ABa"/></data></nuclineage></_ostchild>
      </channel>
    </_ostchild>
  </imageset>
  <nuclineage id="top"><data/></nuclineage>
</ost>"#;

    #[test]
    fn channels_frames_and_objects_are_read() {
        let ost = parse(XML).unwrap();
        assert_eq!(ost.version.as_deref(), Some("3.3"));
        assert_eq!(ost.imageset["sampleID"], "X1");
        assert_eq!(
            ost.imageset["tag"],
            serde_json::json!([{"name": "4d"}, {"name": "good"}])
        );
        let dic = &ost.channels[0];
        assert_eq!(dic.id, "DIC");
        assert_eq!(dic.blob_id.as_deref(), Some("blob-chDIC"));
        assert_eq!(dic.number("resX"), Some(0.1294));
        assert_eq!(dic.data["comression"], 100);
        assert_eq!(dic.data["controller_power"], "d");
        assert_eq!(dic.finite("dispZ"), Some(0.0));
        assert_eq!(
            dic.frames.keys().copied().collect::<Vec<_>>(),
            [10000, 10040]
        );
        assert_eq!(dic.frames[&10000]["timestamp"], 1188755541);
        assert_eq!(dic.frames[&10040]["exposuretime"], 35);
        let gfp = &ost.channels[1];
        assert_eq!(gfp.imageset.as_deref(), Some("im"));
        assert_eq!(gfp.data["binning"], serde_json::json!([2, 4]));
        assert_eq!(gfp.number("binning"), Some(2.0));
        assert_eq!(
            ost.objects,
            [
                OstObject {
                    kind: "nuclineage".into(),
                    id: Some("lin".into()),
                    parents: vec!["im".into(), "GFP".into()],
                },
                OstObject {
                    kind: "nuclineage".into(),
                    id: Some("top".into()),
                    parents: vec![],
                },
            ]
        );
    }

    #[test]
    fn leading_zero_numbers_stay_text() {
        assert_eq!(scalar("00010000"), Value::from("00010000"));
        assert_eq!(scalar("0"), Value::from(0));
        assert_eq!(scalar("0.5"), Value::from(0.5));
        assert_eq!(scalar("HPCR1,8"), Value::from("HPCR1,8"));
        assert_eq!(scalar("inf"), Value::from("inf"));
    }
}
