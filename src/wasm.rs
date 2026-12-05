use wasm_bindgen::prelude::*;

use crate::{
    Config, Graph, Mapper, TrigramIndex as RustTrigramIndex, compact, leaves_to_insert_sql,
    leaves_to_sql,
};

fn config(value: Option<String>) -> Result<Config, JsValue> {
    value.map_or_else(
        || Ok(Config::default()),
        |json| serde_json::from_str(&json).map_err(js_error),
    )
}

/// The browser transport does not carry stable keys, so compact mapping skips them.
fn compact_config(value: Option<String>) -> Result<Config, JsValue> {
    let mut config = config(value)?;
    config.skip_stable_keys = true;
    Ok(config)
}

fn js_error(error: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&error.to_string())
}

#[wasm_bindgen]
pub struct TrigramIndex {
    inner: RustTrigramIndex,
}

#[wasm_bindgen]
impl TrigramIndex {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self {
            inner: RustTrigramIndex::new(),
        }
    }

    pub fn add(&mut self, id: &str, text: &str) {
        self.inner.add(id, text);
    }

    pub fn search(&mut self, query: &str, limit: usize) -> Result<String, JsValue> {
        serde_json::to_string(&self.inner.search(query, limit)).map_err(js_error)
    }
}

impl Default for TrigramIndex {
    fn default() -> Self {
        Self::new()
    }
}

#[wasm_bindgen(js_name = mapJson)]
pub fn map_json(name: &str, input: &str, config_json: Option<String>) -> Result<String, JsValue> {
    let leaves = Mapper::new(config(config_json)?)
        .map_json(name, input.as_bytes())
        .map_err(js_error)?;
    serde_json::to_string(&leaves).map_err(js_error)
}

#[wasm_bindgen(js_name = mapXml)]
pub fn map_xml(name: &str, input: &str, config_json: Option<String>) -> Result<String, JsValue> {
    let leaves = Mapper::new(config(config_json)?)
        .map_xml(name, input)
        .map_err(js_error)?;
    serde_json::to_string(&leaves).map_err(js_error)
}

#[wasm_bindgen(js_name = mapJsonCompact)]
pub fn map_json_compact(
    name: &str,
    input: &[u8],
    config_json: Option<String>,
) -> Result<Vec<u8>, JsValue> {
    let mut encoder = compact::StreamEncoder::new();
    let mut enc_err: Option<String> = None;
    Mapper::new(compact_config(config_json)?)
        .stream_json(name, input, |leaf| {
            if let Err(err) = encoder.push(leaf) {
                enc_err = Some(err);
                return Err(std::io::Error::other("compact encode error"));
            }
            Ok(())
        })
        .map_err(|err| enc_err.take().map_or_else(|| js_error(err), js_error))?;
    encoder.finish().map_err(js_error)
}

#[wasm_bindgen(js_name = mapXmlCompact)]
pub fn map_xml_compact(
    name: &str,
    input: &[u8],
    config_json: Option<String>,
) -> Result<Vec<u8>, JsValue> {
    let input = std::str::from_utf8(input).map_err(js_error)?;
    let mut encoder = compact::StreamEncoder::new();
    let mut enc_err: Option<String> = None;
    Mapper::new(compact_config(config_json)?)
        .stream_xml(name, input, |leaf| {
            if let Err(err) = encoder.push(leaf) {
                enc_err = Some(err);
                return Err(std::io::Error::other("compact encode error"));
            }
            Ok(())
        })
        .map_err(|err| enc_err.take().map_or_else(|| js_error(err), js_error))?;
    encoder.finish().map_err(js_error)
}

#[wasm_bindgen(js_name = jsonToSql)]
pub fn json_to_sql(
    name: &str,
    input: &str,
    config_json: Option<String>,
) -> Result<String, JsValue> {
    let leaves = Mapper::new(config(config_json)?)
        .map_json(name, input.as_bytes())
        .map_err(js_error)?;
    leaves_to_sql([leaves.as_slice()]).map_err(js_error)
}

#[wasm_bindgen(js_name = jsonToInsertSql)]
pub fn json_to_insert_sql(
    name: &str,
    input: &str,
    config_json: Option<String>,
) -> Result<String, JsValue> {
    let leaves = Mapper::new(config(config_json)?)
        .map_json(name, input.as_bytes())
        .map_err(js_error)?;
    leaves_to_insert_sql([leaves.as_slice()]).map_err(js_error)
}

#[wasm_bindgen(js_name = jsonToDot)]
pub fn json_to_dot(
    name: &str,
    input: &str,
    config_json: Option<String>,
) -> Result<String, JsValue> {
    let leaves = Mapper::new(config(config_json)?)
        .map_json(name, input.as_bytes())
        .map_err(js_error)?;
    let mut graph = Graph::new("schema");
    graph.add_subgraph(name, &leaves);
    Ok(graph.to_dot())
}
