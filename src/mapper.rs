use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{self, BufRead};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::hash::{self, Part, RecordKey};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Config {
    #[serde(default)]
    pub column_overrides: Vec<ColumnOverride>,
    #[serde(default)]
    pub column_substitutions: Vec<Substitution>,
    #[serde(default)]
    pub table_names: Vec<String>,
    #[serde(default)]
    pub table_substitutions: Vec<Substitution>,
    /// Leave `key`, `parent_key` and `path_hash` empty, for callers that do not use them.
    /// Mapping is then about as fast as without stable keys.
    #[serde(default)]
    pub skip_stable_keys: bool,
    /// Store arrays of scalars (and nested scalar arrays like GeoJSON coordinates) as a single
    /// compact JSON array leaf instead of exploding each element into a separate child record.
    #[serde(default)]
    pub compact_scalar_arrays: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ColumnOverride {
    pub table: String,
    pub path: String,
    pub target_table: String,
    pub target_path: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Substitution {
    pub from: String,
    pub to: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DataType {
    Boolean,
    Number,
    String,
}

impl fmt::Display for DataType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Boolean => "boolean",
            Self::Number => "number",
            Self::String => "string",
        })
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Leaf {
    pub data_type: DataType,
    pub name: String,
    /// Row number of the record within this mapping. Any change to the document changes it.
    pub id: String,
    pub parent_id: Option<String>,
    pub path: String,
    pub value: Value,
    /// Stable 128-bit record key as 32 hex digits. It depends only on the source name and the
    /// record's position in the document structure, not on the document's values.
    /// Empty when [`Config::skip_stable_keys`] is set.
    pub key: Arc<str>,
    pub parent_key: Option<Arc<str>>,
    /// Stable hash of the record type and field path, from the original key spellings.
    #[serde(with = "hash::i64_string")]
    pub path_hash: i64,
}

/// Borrowed view of an emitted leaf row used by streaming sinks to avoid allocating a `Vec<Leaf>`.
#[derive(Clone, Copy, Debug)]
pub struct LeafRef<'a> {
    pub data_type: DataType,
    pub name: &'a str,
    pub id: &'a str,
    pub parent_id: Option<&'a str>,
    pub path: &'a str,
    pub value: &'a str,
    pub key: &'a str,
    pub parent_key: Option<&'a str>,
    pub root_key: &'a str,
    pub path_hash: i64,
}

impl Leaf {
    /// Zero-copy view of the value's text when it is a NUL-free string, falling back to owned
    /// formatting for numbers, booleans, or strings containing NUL bytes.
    #[must_use]
    pub fn value_text_cow(&self) -> Cow<'_, str> {
        match &self.value {
            Value::String(text) => {
                if text.as_bytes().contains(&0) {
                    Cow::Owned(text.replace('\0', ""))
                } else {
                    Cow::Borrowed(text.as_str())
                }
            }
            Value::Bool(true) => Cow::Borrowed("true"),
            Value::Bool(false) => Cow::Borrowed("false"),
            other => {
                let text = other.to_string();
                if text.as_bytes().contains(&0) {
                    Cow::Owned(text.replace('\0', ""))
                } else {
                    Cow::Owned(text)
                }
            }
        }
    }

    /// The value's text as stored in `nodes.value`. Strings are unchanged, numbers keep their
    /// source spelling and booleans are `true` or `false`. NUL characters are removed, because
    /// PostgreSQL text cannot hold them.
    #[must_use]
    pub fn value_text(&self) -> String {
        self.value_text_cow().into_owned()
    }

    /// The hash of [`Leaf::value_text`], equal to `folio_h64(value)` in the generated SQL.
    #[must_use]
    pub fn value_hash(&self) -> i64 {
        hash::value_hash(&self.value_text_cow())
    }
}

#[derive(Clone, Debug, Default)]
pub struct Mapper {
    config: Config,
}

impl Mapper {
    #[must_use]
    pub fn new(config: Config) -> Self {
        Self { config }
    }

    pub fn map_json(&self, name: &str, input: &[u8]) -> serde_json::Result<Vec<Leaf>> {
        let value = serde_json::from_slice(input)?;
        Ok(self.map_value_with_seed(name, &value, input))
    }

    pub fn map_json_path(
        &self,
        name: &str,
        path: &str,
        input: &[u8],
    ) -> serde_json::Result<Vec<Leaf>> {
        let value: Value = serde_json::from_slice(input)?;
        let selected = path
            .split('.')
            .filter(|part| !part.is_empty())
            .try_fold(&value, |current, part| current.get(part))
            .unwrap_or(&Value::Null);
        Ok(self.map_value_with_seed(name, selected, input))
    }

    #[cfg(feature = "xml")]
    pub fn map_xml(&self, name: &str, input: &str) -> Result<Vec<Leaf>, quick_xml::de::DeError> {
        crate::xml::xml_to_leaves(&self.config, name, input)
    }

    #[cfg(feature = "xml")]
    pub fn stream_xml<F>(&self, name: &str, input: &str, mut on_leaf: F) -> Result<(), io::Error>
    where
        F: FnMut(LeafRef<'_>) -> io::Result<()>,
    {
        crate::xml::stream_xml_leaves(&self.config, name, input, &mut on_leaf)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))
    }

    /// Streams leaves from a JSON byte slice directly into `on_leaf` without building a `Vec<Leaf>`.
    pub fn stream_json<F>(&self, name: &str, input: &[u8], mut on_leaf: F) -> io::Result<()>
    where
        F: FnMut(LeafRef<'_>) -> io::Result<()>,
    {
        let value: Value = serde_json::from_slice(input)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        let mut sink = StreamSink {
            cb: &mut on_leaf,
            error: None,
        };
        let mut state = MapState::new(&self.config, name, input, &mut sink);
        let root = state.root_record(name);
        state.visit(name, "", 0, root, &value);
        if let Some(err) = sink.error {
            return Err(err);
        }
        Ok(())
    }

    /// Streams leaves from newline-delimited JSON (JSONL / NDJSON) one record at a time using O(1) memory.
    pub fn stream_jsonl<R: BufRead, F>(
        &self,
        name: &str,
        mut reader: R,
        mut on_leaf: F,
    ) -> io::Result<u64>
    where
        F: FnMut(LeafRef<'_>) -> io::Result<()>,
    {
        let mut sink = StreamSink {
            cb: &mut on_leaf,
            error: None,
        };
        let mut state = MapState::new(&self.config, name, name.as_bytes(), &mut sink);
        let root = state.root_record(name);
        state.ensure_tree(&root, name);
        let mut line = String::new();
        let mut count = 0u64;
        while reader.read_line(&mut line)? > 0 {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                let value: Value = serde_json::from_str(trimmed).map_err(|err| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("JSONL line {}: {err}", count + 1),
                    )
                })?;
                let child = state.child_record(&root, root.name.clone(), &[], Some(count));
                state.visit(name, "", 0, child, &value);
                count += 1;
                if state.sink.has_error() {
                    break;
                }
            }
            line.clear();
        }
        if let Some(err) = sink.error {
            return Err(err);
        }
        Ok(count)
    }

    /// Streams leaves from a CSV or TSV reader using O(1) memory after a small 4,096-row
    /// column-type inference sample. Every column gets a single canonical type (falling back to
    /// `String` on mixed columns like movie titles containing `"1917"` or `"True"`), preventing
    /// split `field_id`s across typed tables while still preserving exact keys and `_tree` links.
    pub fn stream_delimited<R: BufRead, F>(
        &self,
        name: &str,
        mut reader: R,
        delimiter: u8,
        null_sentinel: Option<&str>,
        mut on_leaf: F,
    ) -> io::Result<u64>
    where
        F: FnMut(LeafRef<'_>) -> io::Result<()>,
    {
        const SAMPLE_ROWS: usize = 4_096;

        let mut sink = StreamSink {
            cb: &mut on_leaf,
            error: None,
        };
        let mut state = MapState::new(&self.config, name, name.as_bytes(), &mut sink);
        let root = state.root_record(name);
        state.ensure_tree(&root, name);

        let mut headers: Vec<String> = Vec::new();
        let mut field_nodes: Vec<u32> = Vec::new();
        let mut col_state: Vec<ColTypeState> = Vec::new();
        let mut col_types: Vec<DataType> = Vec::new();
        let mut sample_buf: Vec<Vec<String>> = Vec::with_capacity(SAMPLE_ROWS.min(1024));
        let mut inferred = false;
        let mut row_index = 0u64;
        let mut first_row = true;

        let emit_row = |state: &mut MapState<'_, &mut StreamSink<'_, F>>,
                        headers: &[String],
                        field_nodes: &[u32],
                        col_types: &[DataType],
                        cells: &mut dyn Iterator<Item = &str>,
                        row_idx: u64| {
            let child = state.child_record(&root, root.name.clone(), &[], Some(row_idx));
            state.ensure_tree(&child, name);
            for (col_idx, cell) in cells.enumerate() {
                if col_idx >= headers.len() {
                    break;
                }
                if cell.is_empty() || null_sentinel.is_some_and(|n| cell == n) {
                    continue;
                }
                let dt = match col_types[col_idx] {
                    DataType::String => DataType::String,
                    DataType::Number => {
                        if infer_csv_type(cell) == DataType::Number {
                            DataType::Number
                        } else {
                            DataType::String
                        }
                    }
                    DataType::Boolean => {
                        if infer_csv_type(cell) == DataType::Boolean {
                            DataType::Boolean
                        } else {
                            DataType::String
                        }
                    }
                };
                state.add_leaf_str(
                    name,
                    &headers[col_idx],
                    &child,
                    field_nodes[col_idx],
                    dt,
                    cell,
                );
            }
        };

        let flush_sample = |state: &mut MapState<'_, &mut StreamSink<'_, F>>,
                            headers: &[String],
                            field_nodes: &[u32],
                            col_state: &[ColTypeState],
                            col_types: &mut Vec<DataType>,
                            sample_buf: &mut Vec<Vec<String>>,
                            row_index: &mut u64| {
            *col_types = col_state.iter().map(|s| s.finalize()).collect();
            for buffered in sample_buf.drain(..) {
                let mut iter = buffered.iter().map(String::as_str);
                emit_row(
                    state,
                    headers,
                    field_nodes,
                    col_types,
                    &mut iter,
                    *row_index,
                );
                *row_index += 1;
                if state.sink.has_error() {
                    break;
                }
            }
        };

        let mut raw_buf = Vec::with_capacity(4096);
        let mut line_str = String::new();

        if delimiter == b'\t' {
            while reader.read_line(&mut line_str)? > 0 {
                let trimmed_end = line_str.trim_end_matches(['\r', '\n']);
                if first_row {
                    let clean = trimmed_end.strip_prefix('\u{feff}').unwrap_or(trimmed_end);
                    headers = clean.split('\t').map(|s| s.trim().to_owned()).collect();
                    field_nodes = headers
                        .iter()
                        .map(|h| state.intern_field_step(0, Part::Key(h.clone())))
                        .collect();
                    col_state = vec![ColTypeState::Unknown; headers.len()];
                    first_row = false;
                } else if !trimmed_end.is_empty() {
                    if !inferred {
                        let owned: Vec<String> =
                            trimmed_end.split('\t').map(str::to_owned).collect();
                        update_col_inference(&mut col_state, &owned, null_sentinel);
                        sample_buf.push(owned);
                        if sample_buf.len() >= SAMPLE_ROWS {
                            inferred = true;
                            flush_sample(
                                &mut state,
                                &headers,
                                &field_nodes,
                                &col_state,
                                &mut col_types,
                                &mut sample_buf,
                                &mut row_index,
                            );
                        }
                    } else {
                        let mut iter = trimmed_end.split('\t');
                        emit_row(
                            &mut state,
                            &headers,
                            &field_nodes,
                            &col_types,
                            &mut iter,
                            row_index,
                        );
                        row_index += 1;
                    }
                    if state.sink.has_error() {
                        break;
                    }
                }
                line_str.clear();
            }
        } else {
            let mut row: Vec<String> = Vec::new();
            let mut csv_parser = StreamingCsvReader::new(&mut reader, delimiter);
            while csv_parser.read_row(&mut row, &mut raw_buf)? {
                if row.is_empty() || (row.len() == 1 && row[0].is_empty()) {
                    continue;
                }
                if first_row {
                    if let Some(first) = row.first_mut()
                        && let Some(stripped) = first.strip_prefix('\u{feff}')
                    {
                        *first = stripped.to_owned();
                    }
                    headers = row.iter().map(|s| s.trim().to_owned()).collect();
                    field_nodes = headers
                        .iter()
                        .map(|h| state.intern_field_step(0, Part::Key(h.clone())))
                        .collect();
                    col_state = vec![ColTypeState::Unknown; headers.len()];
                    first_row = false;
                    continue;
                }
                if !inferred {
                    update_col_inference(&mut col_state, &row, null_sentinel);
                    sample_buf.push(std::mem::take(&mut row));
                    if sample_buf.len() >= SAMPLE_ROWS {
                        inferred = true;
                        flush_sample(
                            &mut state,
                            &headers,
                            &field_nodes,
                            &col_state,
                            &mut col_types,
                            &mut sample_buf,
                            &mut row_index,
                        );
                    }
                } else {
                    let mut iter = row.iter().map(String::as_str);
                    emit_row(
                        &mut state,
                        &headers,
                        &field_nodes,
                        &col_types,
                        &mut iter,
                        row_index,
                    );
                    row_index += 1;
                }
                if state.sink.has_error() {
                    break;
                }
            }
        }

        if !inferred && !sample_buf.is_empty() && !state.sink.has_error() {
            flush_sample(
                &mut state,
                &headers,
                &field_nodes,
                &col_state,
                &mut col_types,
                &mut sample_buf,
                &mut row_index,
            );
        }

        if let Some(err) = sink.error {
            return Err(err);
        }
        Ok(row_index)
    }

    #[must_use]
    pub fn map_value(&self, name: &str, value: &Value) -> Vec<Leaf> {
        let seed = serde_json::to_vec(value).unwrap_or_default();
        self.map_value_with_seed(name, value, &seed)
    }

    fn map_value_with_seed(&self, name: &str, value: &Value, seed: &[u8]) -> Vec<Leaf> {
        let mut sink = VecSink(Vec::new());
        {
            let mut state = MapState::new(&self.config, name, seed, &mut sink);
            let root = state.root_record(name);
            state.visit(name, "", 0, root, value);
        }
        sink.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ColTypeState {
    Unknown,
    AllBool,
    AllNum,
    Text,
}

impl ColTypeState {
    fn observe(&mut self, dt: DataType) {
        *self = match (*self, dt) {
            (Self::Unknown, DataType::Boolean) => Self::AllBool,
            (Self::Unknown, DataType::Number) => Self::AllNum,
            (Self::Unknown, DataType::String) => Self::Text,
            (Self::AllBool, DataType::Boolean) => Self::AllBool,
            (Self::AllNum, DataType::Number) => Self::AllNum,
            _ => Self::Text,
        };
    }

    fn finalize(self) -> DataType {
        match self {
            Self::AllBool => DataType::Boolean,
            Self::AllNum => DataType::Number,
            Self::Unknown | Self::Text => DataType::String,
        }
    }
}

fn update_col_inference(
    col_state: &mut [ColTypeState],
    row: &[String],
    null_sentinel: Option<&str>,
) {
    for (col_idx, cell) in row.iter().enumerate() {
        if col_idx >= col_state.len() {
            break;
        }
        if col_state[col_idx] == ColTypeState::Text {
            continue;
        }
        if cell.is_empty() || null_sentinel.is_some_and(|n| cell == n) {
            continue;
        }
        col_state[col_idx].observe(infer_csv_type(cell));
    }
}

/// Fast conservative type classification for CSV/TSV cells.
/// Keeps leading-zero codes (`"000731"`) as `String` so identifiers stay strings.
pub(crate) fn infer_csv_type(cell: &str) -> DataType {
    let bytes = cell.as_bytes();
    if bytes.is_empty() {
        return DataType::String;
    }
    if cell.eq_ignore_ascii_case("true") || cell.eq_ignore_ascii_case("false") {
        return DataType::Boolean;
    }
    let start = usize::from(bytes[0] == b'-');
    if start >= bytes.len() {
        return DataType::String;
    }
    // Preserve leading-zero identifiers like "000731" as strings.
    if bytes[start] == b'0' && bytes.len() > start + 1 && bytes[start + 1] != b'.' {
        return DataType::String;
    }
    let mut saw_dot = false;
    let mut saw_digit = false;
    for &b in &bytes[start..] {
        if b.is_ascii_digit() {
            saw_digit = true;
        } else if b == b'.' && !saw_dot {
            saw_dot = true;
        } else {
            return DataType::String;
        }
    }
    if saw_digit && bytes[bytes.len() - 1] != b'.' {
        DataType::Number
    } else {
        DataType::String
    }
}

pub(crate) struct StreamingCsvReader<'a, R: BufRead> {
    reader: &'a mut R,
    delimiter: u8,
    eof: bool,
}

impl<'a, R: BufRead> StreamingCsvReader<'a, R> {
    pub(crate) fn new(reader: &'a mut R, delimiter: u8) -> Self {
        Self {
            reader,
            delimiter,
            eof: false,
        }
    }

    pub(crate) fn read_row(
        &mut self,
        out: &mut Vec<String>,
        cell_buf: &mut Vec<u8>,
    ) -> io::Result<bool> {
        out.clear();
        if self.eof {
            return Ok(false);
        }
        cell_buf.clear();
        let mut in_quotes = false;
        let mut saw_any = false;

        loop {
            let available = self.reader.fill_buf()?;
            if available.is_empty() {
                self.eof = true;
                if saw_any {
                    out.push(String::from_utf8_lossy(cell_buf).into_owned());
                    cell_buf.clear();
                    return Ok(true);
                }
                return Ok(false);
            }

            let mut consumed = 0usize;
            let len = available.len();
            while consumed < len {
                let b = available[consumed];
                consumed += 1;
                saw_any = true;

                if in_quotes {
                    if b == b'"' {
                        if consumed < len {
                            if available[consumed] == b'"' {
                                cell_buf.push(b'"');
                                consumed += 1;
                            } else {
                                in_quotes = false;
                            }
                        } else {
                            self.reader.consume(consumed);
                            let next = self.reader.fill_buf()?;
                            if next.first() == Some(&b'"') {
                                cell_buf.push(b'"');
                                self.reader.consume(1);
                            } else {
                                in_quotes = false;
                            }
                            consumed = 0;
                            break;
                        }
                    } else {
                        cell_buf.push(b);
                    }
                } else if b == b'"' && cell_buf.is_empty() {
                    in_quotes = true;
                } else if b == self.delimiter {
                    out.push(String::from_utf8_lossy(cell_buf).into_owned());
                    cell_buf.clear();
                } else if b == b'\n' {
                    if cell_buf.last() == Some(&b'\r') {
                        cell_buf.pop();
                    }
                    out.push(String::from_utf8_lossy(cell_buf).into_owned());
                    cell_buf.clear();
                    self.reader.consume(consumed);
                    return Ok(true);
                } else {
                    cell_buf.push(b);
                }
            }
            if consumed > 0 {
                self.reader.consume(consumed);
            }
        }
    }
}

trait LeafSink {
    fn push_value(
        &mut self,
        data_type: DataType,
        name: &Arc<str>,
        record: &Record,
        path: &Arc<str>,
        value: Value,
        path_hash: i64,
    );

    fn push_str(
        &mut self,
        data_type: DataType,
        name: &Arc<str>,
        record: &Record,
        path: &Arc<str>,
        value: &str,
        path_hash: i64,
    );

    fn has_error(&self) -> bool {
        false
    }
}

struct VecSink(Vec<Leaf>);

impl LeafSink for VecSink {
    fn push_value(
        &mut self,
        data_type: DataType,
        name: &Arc<str>,
        record: &Record,
        path: &Arc<str>,
        value: Value,
        path_hash: i64,
    ) {
        self.0.push(Leaf {
            data_type,
            name: name.to_string(),
            id: record.id.to_string(),
            parent_id: record.parent_id.as_deref().map(str::to_owned),
            path: path.to_string(),
            value,
            key: record.key_hex.clone(),
            parent_key: record.parent_key_hex.clone(),
            path_hash,
        });
    }

    fn push_str(
        &mut self,
        data_type: DataType,
        name: &Arc<str>,
        record: &Record,
        path: &Arc<str>,
        value: &str,
        path_hash: i64,
    ) {
        let json_val = match data_type {
            DataType::String => Value::String(value.to_owned()),
            DataType::Boolean => Value::Bool(value.eq_ignore_ascii_case("true")),
            DataType::Number => {
                serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.to_owned()))
            }
        };
        self.push_value(data_type, name, record, path, json_val, path_hash);
    }
}

struct StreamSink<'a, F: FnMut(LeafRef<'_>) -> io::Result<()>> {
    cb: &'a mut F,
    error: Option<io::Error>,
}

impl<F: FnMut(LeafRef<'_>) -> io::Result<()>> LeafSink for StreamSink<'_, F> {
    fn push_value(
        &mut self,
        data_type: DataType,
        name: &Arc<str>,
        record: &Record,
        path: &Arc<str>,
        value: Value,
        path_hash: i64,
    ) {
        if self.error.is_some() {
            return;
        }
        let text: Cow<'_, str> = match &value {
            Value::String(s) => {
                if s.as_bytes().contains(&0) {
                    Cow::Owned(s.replace('\0', ""))
                } else {
                    Cow::Borrowed(s.as_str())
                }
            }
            Value::Bool(true) => Cow::Borrowed("true"),
            Value::Bool(false) => Cow::Borrowed("false"),
            other => {
                let s = other.to_string();
                if s.as_bytes().contains(&0) {
                    Cow::Owned(s.replace('\0', ""))
                } else {
                    Cow::Owned(s)
                }
            }
        };
        self.emit_str(data_type, name, record, path, &text, path_hash);
    }

    fn push_str(
        &mut self,
        data_type: DataType,
        name: &Arc<str>,
        record: &Record,
        path: &Arc<str>,
        value: &str,
        path_hash: i64,
    ) {
        if self.error.is_some() {
            return;
        }
        if value.as_bytes().contains(&0) {
            let cleaned = value.replace('\0', "");
            self.emit_str(data_type, name, record, path, &cleaned, path_hash);
        } else {
            self.emit_str(data_type, name, record, path, value, path_hash);
        }
    }

    fn has_error(&self) -> bool {
        self.error.is_some()
    }
}

impl<F: FnMut(LeafRef<'_>) -> io::Result<()>> StreamSink<'_, F> {
    #[inline]
    fn emit_str(
        &mut self,
        data_type: DataType,
        name: &Arc<str>,
        record: &Record,
        path: &Arc<str>,
        value: &str,
        path_hash: i64,
    ) {
        let leaf_ref = LeafRef {
            data_type,
            name,
            id: &record.id,
            parent_id: record.parent_id.as_deref(),
            path,
            value,
            key: &record.key_hex,
            parent_key: record.parent_key_hex.as_deref(),
            root_key: &record.root_key_hex,
            path_hash,
        };
        if let Err(err) = (self.cb)(leaf_ref) {
            self.error = Some(err);
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Record {
    pub(crate) seq: u64,
    pub(crate) id: Arc<str>,
    pub(crate) parent_id: Option<Arc<str>>,
    pub(crate) name: Arc<str>,
    key: RecordKey,
    key_hex: Arc<str>,
    parent_key_hex: Option<Arc<str>>,
    root_key_hex: Arc<str>,
    record_type: u32,
}

pub(crate) struct LeafBuilder<'a> {
    state: MapState<'a, VecSink>,
    item_counts: HashMap<(RecordKey, String), u64>,
}

impl<'a> LeafBuilder<'a> {
    pub(crate) fn new(config: &'a Config, name: &str, seed: &[u8]) -> Self {
        let state = MapState::new_owned(config, name, seed, VecSink(Vec::new()));
        Self {
            state,
            item_counts: HashMap::new(),
        }
    }

    pub(crate) fn root(&mut self, name: &str) -> Record {
        let record = self.state.root_record(name);
        self.state.ensure_tree(&record, &record.name);
        record
    }

    pub(crate) fn child(&mut self, parent: &Record, path: &str) -> Record {
        let count = self
            .item_counts
            .entry((parent.key, path.to_owned()))
            .or_insert(0);
        let index = *count;
        *count += 1;
        let child_name = format!("{}__{path}", parent.name);
        let part = [Part::Key(path.to_owned())];
        let record = self
            .state
            .child_record(parent, Arc::from(child_name), &part, Some(index));
        self.state.ensure_tree(&record, &record.name);
        record
    }

    pub(crate) fn add_string(&mut self, record: &Record, path: &str, value: String) {
        let field_id = self.state.intern_xml_path(path);
        let name = record.name.clone();
        self.state
            .add_leaf_value(&name, path, record, field_id, Value::String(value));
    }

    pub(crate) fn finish(self) -> Vec<Leaf> {
        self.state.into_sink().0
    }
}

pub(crate) struct StreamingLeafBuilder<'a, F: FnMut(LeafRef<'_>) -> io::Result<()>> {
    state: MapState<'a, StreamSink<'a, F>>,
    item_counts: HashMap<(RecordKey, String), u64>,
}

impl<'a, F: FnMut(LeafRef<'_>) -> io::Result<()>> StreamingLeafBuilder<'a, F> {
    pub(crate) fn new(config: &'a Config, name: &str, seed: &[u8], cb: &'a mut F) -> Self {
        let sink = StreamSink { cb, error: None };
        Self {
            state: MapState::new_owned(config, name, seed, sink),
            item_counts: HashMap::new(),
        }
    }

    pub(crate) fn root(&mut self, name: &str) -> Record {
        let record = self.state.root_record(name);
        self.state.ensure_tree(&record, &record.name);
        record
    }

    pub(crate) fn child(&mut self, parent: &Record, path: &str) -> Record {
        let count = self
            .item_counts
            .entry((parent.key, path.to_owned()))
            .or_insert(0);
        let index = *count;
        *count += 1;
        let child_name = format!("{}__{path}", parent.name);
        let part = [Part::Key(path.to_owned())];
        let record = self
            .state
            .child_record(parent, Arc::from(child_name), &part, Some(index));
        self.state.ensure_tree(&record, &record.name);
        record
    }

    pub(crate) fn add_string(&mut self, record: &Record, path: &str, value: &str) {
        let field_id = self.state.intern_xml_path(path);
        let name = record.name.clone();
        self.state
            .add_leaf_str(&name, path, record, field_id, DataType::String, value);
    }

    pub(crate) fn finish(self) -> io::Result<()> {
        if let Some(err) = self.state.into_sink().error {
            return Err(err);
        }
        Ok(())
    }
}

struct FieldNode {
    parts: Vec<Part>,
    children: HashMap<String, u32>,
}

struct MapState<'a, S: LeafSink> {
    config: &'a Config,
    ids: IdFactory,
    sink: S,
    tree_nodes: HashSet<u64>,
    overrides: HashMap<(&'a str, &'a str), (&'a str, &'a str)>,
    record_types: Vec<Vec<Part>>,
    record_type_ids: HashMap<Vec<Part>, u32>,
    /// Field trie: node 0 is empty `[]`, node 1 is `[Part::ScalarItem]`, node 2 is `[Part::Tree]`.
    field_nodes: Vec<FieldNode>,
    xml_field_cache: HashMap<String, u32>,
    path_hashes: HashMap<(u32, u32), i64>,
    normalized_names: HashMap<String, Arc<str>>,
    normalized_paths: HashMap<String, Arc<str>>,
    tree_name_arc: Arc<str>,
    tree_path_arc: Arc<str>,
    stable_keys: bool,
}

const FIELD_EMPTY: u32 = 0;
const FIELD_SCALAR_ITEM: u32 = 1;
const FIELD_TREE: u32 = 2;

impl<'a, 'b, S: LeafSink> MapState<'a, &'b mut S> {
    fn new(config: &'a Config, name: &str, seed: &[u8], sink: &'b mut S) -> Self {
        MapState::new_owned(config, name, seed, sink)
    }
}

impl<S: LeafSink> LeafSink for &mut S {
    fn push_value(
        &mut self,
        data_type: DataType,
        name: &Arc<str>,
        record: &Record,
        path: &Arc<str>,
        value: Value,
        path_hash: i64,
    ) {
        (**self).push_value(data_type, name, record, path, value, path_hash);
    }

    fn push_str(
        &mut self,
        data_type: DataType,
        name: &Arc<str>,
        record: &Record,
        path: &Arc<str>,
        value: &str,
        path_hash: i64,
    ) {
        (**self).push_str(data_type, name, record, path, value, path_hash);
    }

    fn has_error(&self) -> bool {
        (**self).has_error()
    }
}

impl<'a, S: LeafSink> MapState<'a, S> {
    fn new_owned(config: &'a Config, name: &str, seed: &[u8], sink: S) -> Self {
        let overrides = config
            .column_overrides
            .iter()
            .map(|item| {
                (
                    (item.table.as_str(), item.path.as_str()),
                    (item.target_table.as_str(), item.target_path.as_str()),
                )
            })
            .collect();

        let field_nodes = vec![
            FieldNode {
                parts: Vec::new(),
                children: HashMap::new(),
            },
            FieldNode {
                parts: vec![Part::ScalarItem],
                children: HashMap::new(),
            },
            FieldNode {
                parts: vec![Part::Tree],
                children: HashMap::new(),
            },
        ];

        Self {
            config,
            ids: IdFactory::new(name, seed),
            sink,
            tree_nodes: HashSet::new(),
            overrides,
            record_types: Vec::new(),
            record_type_ids: HashMap::new(),
            field_nodes,
            xml_field_cache: HashMap::new(),
            path_hashes: HashMap::new(),
            normalized_names: HashMap::new(),
            normalized_paths: HashMap::new(),
            tree_name_arc: Arc::from("_tree"),
            tree_path_arc: Arc::from("name"),
            stable_keys: !config.skip_stable_keys,
        }
    }

    fn into_sink(self) -> S {
        self.sink
    }

    fn intern_field_key(&mut self, parent_field: u32, key: &str) -> u32 {
        if let Some(&child) = self.field_nodes[parent_field as usize].children.get(key) {
            return child;
        }
        let mut parts = self.field_nodes[parent_field as usize].parts.clone();
        parts.push(Part::Key(key.to_owned()));
        let id = u32::try_from(self.field_nodes.len()).unwrap_or(u32::MAX);
        self.field_nodes.push(FieldNode {
            parts,
            children: HashMap::new(),
        });
        self.field_nodes[parent_field as usize]
            .children
            .insert(key.to_owned(), id);
        id
    }

    fn intern_field_step(&mut self, parent_field: u32, part: Part) -> u32 {
        if let Part::Key(ref k) = part {
            return self.intern_field_key(parent_field, k);
        }
        let mut parts = self.field_nodes[parent_field as usize].parts.clone();
        parts.push(part);
        let id = u32::try_from(self.field_nodes.len()).unwrap_or(u32::MAX);
        self.field_nodes.push(FieldNode {
            parts,
            children: HashMap::new(),
        });
        id
    }

    fn intern_xml_path(&mut self, path: &str) -> u32 {
        if let Some(&id) = self.xml_field_cache.get(path) {
            return id;
        }
        let id = u32::try_from(self.field_nodes.len()).unwrap_or(u32::MAX);
        self.field_nodes.push(FieldNode {
            parts: vec![Part::Key(path.to_owned())],
            children: HashMap::new(),
        });
        self.xml_field_cache.insert(path.to_owned(), id);
        id
    }

    fn record_type_id(&mut self, record_type: Vec<Part>) -> u32 {
        if let Some(id) = self.record_type_ids.get(&record_type) {
            return *id;
        }
        let id = u32::try_from(self.record_types.len()).unwrap_or(u32::MAX);
        self.record_types.push(record_type.clone());
        self.record_type_ids.insert(record_type, id);
        id
    }

    #[inline]
    fn path_hash(&mut self, record_type: u32, field_id: u32) -> i64 {
        if !self.stable_keys {
            return 0;
        }
        let cache_key = (record_type, field_id);
        if let Some(&hash) = self.path_hashes.get(&cache_key) {
            return hash;
        }
        let parts = &self.record_types[record_type as usize];
        let field = &self.field_nodes[field_id as usize].parts;
        let hash = hash::path_hash(parts, field);
        self.path_hashes.insert(cache_key, hash);
        hash
    }

    #[inline]
    fn normalize_table_name(&mut self, raw: &str) -> Arc<str> {
        if let Some(cached) = self.normalized_names.get(raw) {
            return cached.clone();
        }
        let normalized = apply_substitutions(to_snake_case(raw), &self.config.table_substitutions);
        let arc: Arc<str> = Arc::from(normalized);
        self.normalized_names.insert(raw.to_owned(), arc.clone());
        arc
    }

    #[inline]
    fn normalize_path(&mut self, raw: &str) -> Arc<str> {
        if let Some(cached) = self.normalized_paths.get(raw) {
            return cached.clone();
        }
        let normalized = apply_substitutions(to_snake_case(raw), &self.config.column_substitutions);
        let arc: Arc<str> = Arc::from(normalized);
        self.normalized_paths.insert(raw.to_owned(), arc.clone());
        arc
    }

    fn root_record(&mut self, name: &str) -> Record {
        let (seq, id) = self.ids.next();
        let name_arc: Arc<str> = Arc::from(name);
        if !self.stable_keys {
            let empty: Arc<str> = Arc::from("");
            return Record {
                seq,
                id,
                parent_id: None,
                name: name_arc,
                key: [0; 16],
                key_hex: empty.clone(),
                parent_key_hex: None,
                root_key_hex: empty,
                record_type: 0,
            };
        }
        let steps = vec![Part::Source(name.to_owned())];
        let key = hash::record_key(None, &steps, None);
        let key_hex: Arc<str> = Arc::from(hash::key_hex(&key));
        Record {
            seq,
            id,
            parent_id: None,
            name: name_arc,
            key,
            root_key_hex: key_hex.clone(),
            key_hex,
            parent_key_hex: None,
            record_type: self.record_type_id(steps),
        }
    }

    fn child_record(
        &mut self,
        parent: &Record,
        name: Arc<str>,
        steps: &[Part],
        index: Option<u64>,
    ) -> Record {
        let (seq, id) = self.ids.next();
        if !self.stable_keys {
            return Record {
                seq,
                id,
                parent_id: Some(parent.id.clone()),
                name,
                key: [0; 16],
                key_hex: parent.key_hex.clone(),
                parent_key_hex: None,
                root_key_hex: parent.root_key_hex.clone(),
                record_type: 0,
            };
        }
        let key = hash::record_key(Some(&parent.key), steps, index);
        let parent_type = &self.record_types[parent.record_type as usize];
        let mut record_type = Vec::with_capacity(parent_type.len() + steps.len() + 1);
        record_type.extend_from_slice(parent_type);
        record_type.extend(steps.iter().cloned());
        if index.is_some() {
            record_type.push(Part::Items);
        }
        let key_hex: Arc<str> = Arc::from(hash::key_hex(&key));
        Record {
            seq,
            id,
            parent_id: Some(parent.id.clone()),
            name,
            key,
            key_hex,
            parent_key_hex: Some(parent.key_hex.clone()),
            root_key_hex: parent.root_key_hex.clone(),
            record_type: self.record_type_id(record_type),
        }
    }

    fn visit(
        &mut self,
        name: &str,
        path: &str,
        mut field_id: u32,
        mut record: Record,
        value: &Value,
    ) {
        if value.is_null() || self.sink.has_error() {
            return;
        }

        let mut owned_name = None;
        let mut current_path = path;

        if !self.config.table_names.is_empty()
            && self.config.table_names.iter().any(|item| item == path)
        {
            let promoted = path.to_owned();
            let mut steps = self.field_nodes[field_id as usize].parts.clone();
            steps.push(Part::Table);
            record = self.child_record(&record, Arc::from(promoted.as_str()), &steps, None);
            owned_name = Some(promoted);
            current_path = "";
            field_id = FIELD_EMPTY;
        }

        let current_name = owned_name.as_deref().unwrap_or(name);
        self.ensure_tree(&record, current_name);

        match value {
            Value::Bool(_) | Value::Number(_) | Value::String(_) => {
                let effective_field = if field_id == FIELD_EMPTY {
                    FIELD_SCALAR_ITEM
                } else {
                    field_id
                };
                let effective_path = if current_path.is_empty() {
                    "value"
                } else {
                    current_path
                };
                self.add_leaf_value(
                    current_name,
                    effective_path,
                    &record,
                    effective_field,
                    value.clone(),
                );
            }
            Value::Array(items) => {
                if self.config.compact_scalar_arrays
                    && !current_path.is_empty()
                    && is_scalar_array(items)
                {
                    let effective_field = if field_id == FIELD_EMPTY {
                        FIELD_SCALAR_ITEM
                    } else {
                        field_id
                    };
                    if let Ok(compact_json) = serde_json::to_string(value) {
                        self.add_leaf_value(
                            current_name,
                            current_path,
                            &record,
                            effective_field,
                            Value::String(compact_json),
                        );
                    }
                    return;
                }

                let next_name: Arc<str> = if !current_path.is_empty() && !current_name.is_empty() {
                    Arc::from(format!("{current_name}__{current_path}"))
                } else {
                    Arc::from(current_name)
                };
                let steps = self.field_nodes[field_id as usize].parts.clone();
                for (index, item) in items.iter().enumerate() {
                    if self.sink.has_error() {
                        break;
                    }
                    let index = u64::try_from(index).unwrap_or(u64::MAX);
                    let child = self.child_record(&record, next_name.clone(), &steps, Some(index));
                    self.visit(&next_name, "", FIELD_EMPTY, child, item);
                }
            }
            Value::Object(items) => {
                for (key, item) in items {
                    if self.sink.has_error() {
                        break;
                    }
                    let next_field = self.intern_field_key(field_id, key);
                    if current_path.is_empty() {
                        self.visit(current_name, key, next_field, record.clone(), item);
                    } else {
                        let next_path = format!("{current_path}__{key}");
                        self.visit(current_name, &next_path, next_field, record.clone(), item);
                    }
                }
            }
            Value::Null => {}
        }
    }

    fn add_leaf_value(
        &mut self,
        raw_name: &str,
        raw_path: &str,
        record: &Record,
        mut field_id: u32,
        value: Value,
    ) {
        let mut name = self.normalize_table_name(raw_name);
        let mut path = self.normalize_path(raw_path);
        let mut override_record = None;

        if !self.overrides.is_empty()
            && let Some((target_table, target_path)) =
                self.overrides.get(&(name.as_ref(), path.as_ref())).copied()
        {
            let steps = [
                Part::Override(target_table.to_owned()),
                Part::Key(target_path.to_owned()),
            ];
            let child = self.child_record(record, Arc::from(target_table), &steps, None);
            field_id = self.intern_field_key(FIELD_EMPTY, target_path);
            name = Arc::from(target_table);
            path = Arc::from(target_path);
            override_record = Some(child);
        }

        let active_record = override_record.as_ref().unwrap_or(record);
        let data_type = match value {
            Value::Bool(_) => DataType::Boolean,
            Value::Number(_) => DataType::Number,
            Value::String(_) => DataType::String,
            _ => unreachable!("scalar values become leaves"),
        };

        let path_hash = self.path_hash(active_record.record_type, field_id);
        self.sink
            .push_value(data_type, &name, active_record, &path, value, path_hash);
        self.ensure_tree(active_record, &name);
    }

    fn add_leaf_str(
        &mut self,
        raw_name: &str,
        raw_path: &str,
        record: &Record,
        mut field_id: u32,
        data_type: DataType,
        value: &str,
    ) {
        let mut name = self.normalize_table_name(raw_name);
        let mut path = self.normalize_path(raw_path);
        let mut override_record = None;

        if !self.overrides.is_empty()
            && let Some((target_table, target_path)) =
                self.overrides.get(&(name.as_ref(), path.as_ref())).copied()
        {
            let steps = [
                Part::Override(target_table.to_owned()),
                Part::Key(target_path.to_owned()),
            ];
            let child = self.child_record(record, Arc::from(target_table), &steps, None);
            field_id = self.intern_field_key(FIELD_EMPTY, target_path);
            name = Arc::from(target_table);
            path = Arc::from(target_path);
            override_record = Some(child);
        }

        let active_record = override_record.as_ref().unwrap_or(record);
        let path_hash = self.path_hash(active_record.record_type, field_id);
        self.sink
            .push_str(data_type, &name, active_record, &path, value, path_hash);
        self.ensure_tree(active_record, &name);
    }

    fn ensure_tree(&mut self, record: &Record, name: &str) {
        if self.tree_nodes.insert(record.seq) {
            let path_hash = self.path_hash(record.record_type, FIELD_TREE);
            let snake_name = self.normalize_tree_name(name);
            let tree_name = self.tree_name_arc.clone();
            let tree_path = self.tree_path_arc.clone();
            self.sink.push_str(
                DataType::String,
                &tree_name,
                record,
                &tree_path,
                &snake_name,
                path_hash,
            );
        }
    }

    #[inline]
    fn normalize_tree_name(&mut self, raw: &str) -> Arc<str> {
        if self.config.table_substitutions.is_empty() {
            return self.normalize_table_name(raw);
        }
        Arc::from(to_snake_case(raw))
    }
}

/// Returns true if every element (recursively) is a primitive scalar (e.g., GeoJSON coordinates,
/// vectors, tags) and the array is non-empty.
fn is_scalar_array(items: &[Value]) -> bool {
    !items.is_empty()
        && items.iter().all(|item| match item {
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => true,
            Value::Array(inner) => is_scalar_array(inner),
            Value::Object(_) => false,
        })
}

struct IdFactory {
    prefix: String,
    next: u64,
}

impl IdFactory {
    fn new(name: &str, seed: &[u8]) -> Self {
        let mut digest = Sha256::new();
        digest.update(name.as_bytes());
        digest.update([0]);
        digest.update(seed);
        let hash = digest.finalize();
        let mut prefix = String::with_capacity(25);
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        for &byte in &hash[..12] {
            prefix.push(char::from(DIGITS[usize::from(byte >> 4)]));
            prefix.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
        }
        prefix.push('-');
        Self { prefix, next: 0 }
    }

    #[inline]
    fn next(&mut self) -> (u64, Arc<str>) {
        let seq = self.next;
        self.next += 1;
        let mut id = String::with_capacity(self.prefix.len() + 16);
        id.push_str(&self.prefix);
        use std::fmt::Write as _;
        let _ = write!(&mut id, "{seq:x}");
        (seq, Arc::from(id))
    }
}

fn apply_substitutions(mut value: String, substitutions: &[Substitution]) -> String {
    for substitution in substitutions {
        value = value.replace(&substitution.from, &substitution.to);
    }
    value
}

pub(crate) fn to_snake_case(value: &str) -> String {
    if value.is_ascii() {
        return to_snake_case_ascii(value.as_bytes());
    }
    let mut output = String::with_capacity(value.len());
    let chars: Vec<char> = value.chars().collect();

    for (index, character) in chars.iter().copied().enumerate() {
        if matches!(character, '-' | '#') {
            continue;
        }

        let previous = index
            .checked_sub(1)
            .and_then(|item| chars.get(item))
            .copied();
        let next = chars.get(index + 1).copied();
        let boundary = character.is_uppercase()
            && previous.is_some_and(|item| item.is_lowercase() || item.is_ascii_digit())
            || character.is_uppercase()
                && previous.is_some_and(|item| item.is_uppercase())
                && next.is_some_and(char::is_lowercase);

        if boundary && !output.ends_with('_') {
            output.push('_');
        }
        for lower in character.to_lowercase() {
            output.push(lower);
        }
    }

    while output.contains("___") {
        output = output.replace("___", "__");
    }
    output
}

fn to_snake_case_ascii(bytes: &[u8]) -> String {
    let mut out = Vec::with_capacity(bytes.len() + 4);
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'-' || b == b'#' {
            continue;
        }
        let prev = i.checked_sub(1).and_then(|idx| bytes.get(idx)).copied();
        let next = bytes.get(i + 1).copied();
        let is_upper = b.is_ascii_uppercase();
        let boundary = is_upper
            && prev.is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit())
            || is_upper
                && prev.is_some_and(|p| p.is_ascii_uppercase())
                && next.is_some_and(|n| n.is_ascii_lowercase());
        if boundary && out.last() != Some(&b'_') {
            out.push(b'_');
        }
        out.push(b.to_ascii_lowercase());
    }
    // Collapse "___" -> "__" in-place without allocating if absent.
    let mut output = String::from_utf8(out).expect("ASCII input produces valid UTF-8");
    while output.contains("___") {
        output = output.replace("___", "__");
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snake_case_preserves_double_underscore_paths() {
        assert_eq!(to_snake_case("ObjectA__SubObject"), "object_a__sub_object");
        assert_eq!(to_snake_case("HTTPResult"), "http_result");
    }

    #[test]
    fn compact_scalar_arrays_collapses_coordinates() {
        let config = Config {
            compact_scalar_arrays: true,
            ..Config::default()
        };
        let leaves = Mapper::new(config)
            .map_json(
                "geo",
                br#"{"name":"UK","coords":[[[-0.1,51.5],[0.2,51.6]]]}"#,
            )
            .unwrap();
        assert_eq!(leaves.iter().filter(|l| l.name != "_tree").count(), 2);
        let coords = leaves.iter().find(|l| l.path == "coords").unwrap();
        assert_eq!(coords.value_text(), "[[[-0.1,51.5],[0.2,51.6]]]");
    }
}
