//! Phase 1 & Phase 2 Folio Data Lake writers:
//! - [`DirectLakeWriter`]: Zero-duplication PostgreSQL 19 lake (`--sql-layout direct-lake`)
//!   that streams dense tabular CSV/TSV directly into typed `lake.mat_<entity>` tables,
//!   replaces full EAV duplication with a slim 20-byte `folio_search(norm_hash, field_id, rid)`
//!   inverted index, stores only rare unpromoted fields in `folio_overflow` (accessible via
//!   `folio_attr(record_key, 'path')`), and supports transactional `--sql-mode delta` upserts.
//! - [`ParquetLakeWriter`] (feature `parquet`): Direct ZSTD-compressed Apache Parquet emitter
//!   (`--format parquet`) plus PostgreSQL 19 hot-delta + DuckDB 2.0 HTAP view scripts.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::hash::{self, Part};
use crate::mapper::{StreamingCsvReader, infer_csv_type, to_snake_case};
use crate::sql::{
    AUTO_INDEX_FN_SQL, NORM_FUNCTIONS, clean_name_cow, is_iso8601_timestamp, quote_ident,
    sanitize_pg_ident, sql_lit, unique_pg_ident, write_copy_escaped,
};
use crate::{DataType, LeafRef};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LakeColType {
    Text,
    Number,
    Boolean,
    Timestamp,
}

impl LakeColType {
    fn type_code(self) -> u8 {
        match self {
            Self::Text => 0,
            Self::Number => 1,
            Self::Boolean => 2,
            Self::Timestamp => 3,
        }
    }

    fn pg_type(self) -> &'static str {
        match self {
            Self::Text => "TEXT",
            Self::Number => "NUMERIC",
            Self::Boolean => "BOOLEAN",
            Self::Timestamp => "TIMESTAMPTZ",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TabularColState {
    Unknown,
    AllBool,
    AllNum,
    AllTs,
    Text,
}

impl TabularColState {
    fn observe(&mut self, cell: &str) {
        if *self == Self::Text {
            return;
        }
        let dt = classify_tabular_cell(cell);
        *self = match (*self, dt) {
            (Self::Unknown, LakeColType::Boolean) => Self::AllBool,
            (Self::Unknown, LakeColType::Number) => Self::AllNum,
            (Self::Unknown, LakeColType::Timestamp) => Self::AllTs,
            (Self::Unknown, LakeColType::Text) => Self::Text,
            (Self::AllBool, LakeColType::Boolean) => Self::AllBool,
            (Self::AllNum, LakeColType::Number) => Self::AllNum,
            (Self::AllTs, LakeColType::Timestamp) => Self::AllTs,
            _ => Self::Text,
        };
    }

    fn finalize(self) -> LakeColType {
        match self {
            Self::AllBool => LakeColType::Boolean,
            Self::AllNum => LakeColType::Number,
            Self::AllTs => LakeColType::Timestamp,
            Self::Unknown | Self::Text => LakeColType::Text,
        }
    }
}

fn classify_tabular_cell(cell: &str) -> LakeColType {
    match infer_csv_type(cell) {
        DataType::Boolean => LakeColType::Boolean,
        DataType::Number => LakeColType::Number,
        DataType::String => {
            if is_iso8601_timestamp(cell) {
                LakeColType::Timestamp
            } else {
                LakeColType::Text
            }
        }
    }
}

fn should_index_search(col_type: LakeColType, val: &str) -> bool {
    match col_type {
        LakeColType::Text => {
            let len = val.len();
            (2..=64).contains(&len)
        }
        LakeColType::Number | LakeColType::Boolean | LakeColType::Timestamp => false,
    }
}

struct DirectDataset {
    dataset_id: i16,
    source_name: String,
    search_rows: u64,
    tabular_table: Option<DirectTabularMeta>,
    nested_stage: Option<NestedStageMeta>,
}

struct DirectTabularMeta {
    table_name: String,
    rel_name: String,
    columns: Vec<DirectColumnMeta>,
    row_count: u64,
}

struct DirectColumnMeta {
    field_id: i32,
    raw_name: String,
    sql_name: String,
    col_type: LakeColType,
    path_hash: i64,
    row_count: u64,
}

struct NestedStageMeta {
    rec_rows: u64,
    text_rows: u64,
    num_rows: u64,
    bool_rows: u64,
    ts_rows: u64,
    has_nested_children: bool,
    table_stats: BTreeMap<String, (u64, bool)>,
    fields: Vec<NestedFieldMeta>,
}

struct NestedFieldMeta {
    field_id: i32,
    table_name: String,
    field_path: String,
    path_hash: i64,
    data_type: u8,
    row_count: u64,
}

/// Zero-duplication PostgreSQL 19 Data Lake writer:
/// - Streams dense tabular CSV/TSV files directly into typed `lake.mat_<entity>` tables (zero EAV rows!)
/// - Indexes identifier/text values into a slim 20-byte `folio_search(norm_hash, field_id, rid)` table
/// - Stages nested XML/JSON/GeoJSON/JSONL into temporary partitions, promotes dense columns into
///   `lake.mat_<entity>`, copies rare `<5%` fields into `folio_overflow`, and drops staging leaves.
pub struct DirectLakeWriter {
    spool_dir: PathBuf,
    datasets: Vec<DirectDataset>,
    next_field_id: i32,
    used_rel_names: HashSet<String>,
    dense_fill_ratio: f64,
    max_columns: usize,
}

impl DirectLakeWriter {
    pub fn new() -> io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let spool_dir = std::env::temp_dir().join(format!(
            "folio_direct_lake_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&spool_dir)?;
        Ok(Self {
            spool_dir,
            datasets: Vec::new(),
            next_field_id: 1,
            used_rel_names: HashSet::new(),
            dense_fill_ratio: 0.05,
            max_columns: 200,
        })
    }

    fn alloc_dataset_id(&self) -> io::Result<i16> {
        i16::try_from(self.datasets.len() + 1)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many datasets"))
    }

    fn spool_path(&self, dataset_id: i16, kind: &str) -> PathBuf {
        self.spool_dir.join(format!("d{dataset_id}_{kind}.tsv"))
    }

    /// Streams a CSV or TSV reader directly into a typed `lake.mat_<entity>` COPY spool + slim
    /// `folio_search` spool with O(1) memory after a 4,096-row column-type inference sample.
    /// Produces zero EAV `leaves_*` rows!
    pub fn ingest_delimited<R: BufRead>(
        &mut self,
        source_name: &str,
        mut reader: R,
        delimiter: u8,
        null_sentinel: Option<&str>,
    ) -> io::Result<u64> {
        const SAMPLE_ROWS: usize = 4_096;

        let dataset_id = self.alloc_dataset_id()?;
        let table_name = to_snake_case(source_name);
        let rel_name = unique_pg_ident(&sanitize_pg_ident(&table_name), &mut self.used_rel_names);

        let root_steps = [Part::Source(source_name.to_owned())];
        let root_key = hash::record_key(None, &root_steps, None);
        let root_hex = hash::key_hex(&root_key);
        let row_record_type = [Part::Source(source_name.to_owned()), Part::Items];

        let mut headers: Vec<String> = Vec::new();
        let mut col_states: Vec<TabularColState> = Vec::new();
        let mut sample_buf: Vec<Vec<String>> = Vec::with_capacity(SAMPLE_ROWS.min(1024));
        let mut columns: Vec<DirectColumnMeta> = Vec::new();
        let mut inferred = false;
        let mut row_index = 0u64;
        let mut first_row = true;
        let mut search_rows = 0u64;

        let mut table_writer = BufWriter::with_capacity(
            256 * 1024,
            File::create(self.spool_path(dataset_id, "typed"))?,
        );
        let mut search_writer = BufWriter::with_capacity(
            256 * 1024,
            File::create(self.spool_path(dataset_id, "search"))?,
        );

        let init_columns = |headers: &[String],
                            col_states: &[TabularColState],
                            next_field_id: &mut i32|
         -> Vec<DirectColumnMeta> {
            let mut used_cols: HashSet<String> = HashSet::from([
                "rid".to_owned(),
                "record_key".to_owned(),
                "parent_key".to_owned(),
                "root_key".to_owned(),
            ]);
            headers
                .iter()
                .enumerate()
                .map(|(i, raw)| {
                    let field_id = *next_field_id;
                    *next_field_id += 1;
                    let path_norm = to_snake_case(raw);
                    let sql_name = unique_pg_ident(&sanitize_pg_ident(&path_norm), &mut used_cols);
                    let ph = hash::path_hash(&row_record_type, &[Part::Key(raw.clone())]);
                    DirectColumnMeta {
                        field_id,
                        raw_name: path_norm,
                        sql_name,
                        col_type: col_states[i].finalize(),
                        path_hash: ph,
                        row_count: 0,
                    }
                })
                .collect()
        };

        let write_one_row = |table_writer: &mut BufWriter<File>,
                             search_writer: &mut BufWriter<File>,
                             columns: &mut [DirectColumnMeta],
                             search_rows: &mut u64,
                             row_idx: u64,
                             cells: &[&str]|
         -> io::Result<()> {
            let rec_key = hash::record_key(Some(&root_key), &[], Some(row_idx));
            let rec_hex_bytes = hash::key_hex_bytes(&rec_key);
            let rec_hex = std::str::from_utf8(&rec_hex_bytes).expect("ascii hex");
            let rid = hash::record_rid_from_hex(rec_hex);

            write!(table_writer, "{rid}\t{rec_hex}\t{root_hex}\t{root_hex}")?;
            for (ci, col) in columns.iter_mut().enumerate() {
                table_writer.write_all(b"\t")?;
                let raw_cell = cells.get(ci).copied().unwrap_or("");
                if raw_cell.is_empty() || null_sentinel.is_some_and(|n| raw_cell == n) {
                    table_writer.write_all(b"\\N")?;
                    continue;
                }
                let valid = match col.col_type {
                    LakeColType::Text => true,
                    LakeColType::Number => infer_csv_type(raw_cell) == DataType::Number,
                    LakeColType::Boolean => infer_csv_type(raw_cell) == DataType::Boolean,
                    LakeColType::Timestamp => is_iso8601_timestamp(raw_cell),
                };
                if !valid {
                    table_writer.write_all(b"\\N")?;
                    continue;
                }
                col.row_count += 1;
                match col.col_type {
                    LakeColType::Boolean => {
                        let b = if raw_cell.eq_ignore_ascii_case("true") {
                            b"t"
                        } else {
                            b"f"
                        };
                        table_writer.write_all(b)?;
                    }
                    _ => write_copy_escaped(table_writer, raw_cell)?,
                }
                if should_index_search(col.col_type, raw_cell) {
                    let nh = crate::norm_value_hash(raw_cell);
                    writeln!(search_writer, "{dataset_id}\t{nh}\t{}\t{rid}", col.field_id)?;
                    *search_rows += 1;
                }
            }
            table_writer.write_all(b"\n")
        };

        let mut line_str = String::new();
        let mut raw_buf = Vec::with_capacity(4096);

        if delimiter == b'\t' {
            while reader.read_line(&mut line_str)? > 0 {
                let trimmed_end = line_str.trim_end_matches(['\r', '\n']);
                if first_row {
                    let clean = trimmed_end.strip_prefix('\u{feff}').unwrap_or(trimmed_end);
                    headers = clean.split('\t').map(|s| s.trim().to_owned()).collect();
                    col_states = vec![TabularColState::Unknown; headers.len()];
                    first_row = false;
                } else if !trimmed_end.is_empty() {
                    if !inferred {
                        let owned: Vec<String> =
                            trimmed_end.split('\t').map(str::to_owned).collect();
                        for (ci, cell) in owned.iter().enumerate() {
                            if ci < col_states.len()
                                && !cell.is_empty()
                                && !null_sentinel.is_some_and(|n| cell == n)
                            {
                                col_states[ci].observe(cell);
                            }
                        }
                        sample_buf.push(owned);
                        if sample_buf.len() >= SAMPLE_ROWS {
                            inferred = true;
                            columns = init_columns(&headers, &col_states, &mut self.next_field_id);
                            for buf_row in sample_buf.drain(..) {
                                let refs: Vec<&str> = buf_row.iter().map(String::as_str).collect();
                                write_one_row(
                                    &mut table_writer,
                                    &mut search_writer,
                                    &mut columns,
                                    &mut search_rows,
                                    row_index,
                                    &refs,
                                )?;
                                row_index += 1;
                            }
                        }
                    } else {
                        let refs: Vec<&str> = trimmed_end.split('\t').collect();
                        write_one_row(
                            &mut table_writer,
                            &mut search_writer,
                            &mut columns,
                            &mut search_rows,
                            row_index,
                            &refs,
                        )?;
                        row_index += 1;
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
                    col_states = vec![TabularColState::Unknown; headers.len()];
                    first_row = false;
                    continue;
                }
                if !inferred {
                    for (ci, cell) in row.iter().enumerate() {
                        if ci < col_states.len()
                            && !cell.is_empty()
                            && !null_sentinel.is_some_and(|n| cell == n)
                        {
                            col_states[ci].observe(cell);
                        }
                    }
                    sample_buf.push(std::mem::take(&mut row));
                    if sample_buf.len() >= SAMPLE_ROWS {
                        inferred = true;
                        columns = init_columns(&headers, &col_states, &mut self.next_field_id);
                        for buf_row in sample_buf.drain(..) {
                            let refs: Vec<&str> = buf_row.iter().map(String::as_str).collect();
                            write_one_row(
                                &mut table_writer,
                                &mut search_writer,
                                &mut columns,
                                &mut search_rows,
                                row_index,
                                &refs,
                            )?;
                            row_index += 1;
                        }
                    }
                } else {
                    let refs: Vec<&str> = row.iter().map(String::as_str).collect();
                    write_one_row(
                        &mut table_writer,
                        &mut search_writer,
                        &mut columns,
                        &mut search_rows,
                        row_index,
                        &refs,
                    )?;
                    row_index += 1;
                }
            }
        }

        if !inferred && !headers.is_empty() {
            columns = init_columns(&headers, &col_states, &mut self.next_field_id);
            for buf_row in sample_buf.drain(..) {
                let refs: Vec<&str> = buf_row.iter().map(String::as_str).collect();
                write_one_row(
                    &mut table_writer,
                    &mut search_writer,
                    &mut columns,
                    &mut search_rows,
                    row_index,
                    &refs,
                )?;
                row_index += 1;
            }
        }

        table_writer.flush()?;
        search_writer.flush()?;

        self.datasets.push(DirectDataset {
            dataset_id,
            source_name: source_name.to_owned(),
            search_rows,
            tabular_table: Some(DirectTabularMeta {
                table_name,
                rel_name,
                columns,
                row_count: row_index,
            }),
            nested_stage: None,
        });

        Ok(row_index)
    }

    /// Streams a nested/semi-structured source (JSON, GeoJSON, JSONL, XML) through temporary
    /// staging files that are promoted to typed `lake.mat_<entity>` tables + slim `folio_search`
    /// + sparse `folio_overflow`, then immediately dropped in PostgreSQL (zero lingering EAV bloat!).
    pub fn ingest_nested<F>(&mut self, source_name: &str, stream_fn: F) -> io::Result<()>
    where
        F: FnOnce(&mut dyn FnMut(LeafRef<'_>) -> io::Result<()>) -> io::Result<()>,
    {
        let dataset_id = self.alloc_dataset_id()?;
        let mut rec_w = BufWriter::with_capacity(
            128 * 1024,
            File::create(self.spool_path(dataset_id, "s_rec"))?,
        );
        let mut text_w = BufWriter::with_capacity(
            256 * 1024,
            File::create(self.spool_path(dataset_id, "s_text"))?,
        );
        let mut num_w = BufWriter::with_capacity(
            128 * 1024,
            File::create(self.spool_path(dataset_id, "s_num"))?,
        );
        let mut bool_w = BufWriter::with_capacity(
            32 * 1024,
            File::create(self.spool_path(dataset_id, "s_bool"))?,
        );
        let mut ts_w = BufWriter::with_capacity(
            64 * 1024,
            File::create(self.spool_path(dataset_id, "s_ts"))?,
        );
        let mut search_w = BufWriter::with_capacity(
            256 * 1024,
            File::create(self.spool_path(dataset_id, "search"))?,
        );

        let mut rec_rows = 0u64;
        let mut text_rows = 0u64;
        let mut num_rows = 0u64;
        let mut bool_rows = 0u64;
        let mut ts_rows = 0u64;
        let mut search_rows = 0u64;
        let mut has_nested_children = false;

        let mut table_stats_cache: HashMap<i64, (String, u64, bool)> = HashMap::new();
        let mut field_ids: HashMap<(i64, u8), usize> = HashMap::new();
        let mut fields: Vec<NestedFieldMeta> = Vec::new();
        let mut next_fid = self.next_field_id;

        {
            let mut on_leaf = |leaf: LeafRef<'_>| -> io::Result<()> {
                if leaf.key.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "record keys required for direct lake output",
                    ));
                }
                let rid = hash::record_rid_from_hex(leaf.key);
                if leaf.name == "_tree" {
                    let is_deep_child = leaf.parent_key.is_some_and(|pk| pk != leaf.root_key);
                    if is_deep_child {
                        has_nested_children = true;
                    }
                    if let Some(entry) = table_stats_cache.get_mut(&leaf.path_hash) {
                        entry.1 += 1;
                        if is_deep_child {
                            entry.2 = true;
                        }
                    } else {
                        let clean_tbl = clean_name_cow(leaf.value).into_owned();
                        table_stats_cache.insert(leaf.path_hash, (clean_tbl, 1, is_deep_child));
                    }
                    write!(rec_w, "{rid}\t{}\t", leaf.key)?;
                    match leaf.parent_key {
                        Some(pk) => rec_w.write_all(pk.as_bytes())?,
                        None => rec_w.write_all(b"\\N")?,
                    }
                    write!(rec_w, "\t{}\t", leaf.root_key)?;
                    write_copy_escaped(&mut rec_w, leaf.value)?;
                    rec_w.write_all(b"\n")?;
                    rec_rows += 1;
                    return Ok(());
                }

                let type_code: u8 = match leaf.data_type {
                    DataType::String => {
                        if is_iso8601_timestamp(leaf.value) {
                            3
                        } else {
                            0
                        }
                    }
                    DataType::Number => 1,
                    DataType::Boolean => 2,
                };
                let fid = if let Some(&idx) = field_ids.get(&(leaf.path_hash, type_code)) {
                    fields[idx].row_count += 1;
                    fields[idx].field_id
                } else {
                    let clean = clean_name_cow(leaf.name);
                    let id = next_fid;
                    next_fid += 1;
                    let idx = fields.len();
                    fields.push(NestedFieldMeta {
                        field_id: id,
                        table_name: clean.into_owned(),
                        field_path: leaf.path.to_owned(),
                        path_hash: leaf.path_hash,
                        data_type: type_code,
                        row_count: 1,
                    });
                    field_ids.insert((leaf.path_hash, type_code), idx);
                    id
                };

                match type_code {
                    0 => {
                        write!(text_w, "{fid}\t{rid}\t{}\t", leaf.key)?;
                        write_copy_escaped(&mut text_w, leaf.value)?;
                        text_w.write_all(b"\n")?;
                        text_rows += 1;
                        if should_index_search(LakeColType::Text, leaf.value) {
                            let nh = crate::norm_value_hash(leaf.value);
                            writeln!(search_w, "{dataset_id}\t{nh}\t{fid}\t{rid}")?;
                            search_rows += 1;
                        }
                    }
                    1 => {
                        write!(num_w, "{fid}\t{rid}\t{}\t", leaf.key)?;
                        write_copy_escaped(&mut num_w, leaf.value)?;
                        num_w.write_all(b"\n")?;
                        num_rows += 1;
                        if should_index_search(LakeColType::Number, leaf.value) {
                            let nh = crate::norm_value_hash(leaf.value);
                            writeln!(search_w, "{dataset_id}\t{nh}\t{fid}\t{rid}")?;
                            search_rows += 1;
                        }
                    }
                    2 => {
                        let b = if leaf.value.eq_ignore_ascii_case("true") {
                            "t"
                        } else {
                            "f"
                        };
                        writeln!(bool_w, "{fid}\t{rid}\t{}\t{b}", leaf.key)?;
                        bool_rows += 1;
                    }
                    3 => {
                        write!(ts_w, "{fid}\t{rid}\t{}\t", leaf.key)?;
                        write_copy_escaped(&mut ts_w, leaf.value)?;
                        ts_w.write_all(b"\n")?;
                        ts_rows += 1;
                    }
                    _ => unreachable!(),
                }
                Ok(())
            };
            stream_fn(&mut on_leaf)?;
        }

        self.next_field_id = next_fid;
        rec_w.flush()?;
        text_w.flush()?;
        num_w.flush()?;
        bool_w.flush()?;
        ts_w.flush()?;
        search_w.flush()?;

        let mut table_stats: BTreeMap<String, (u64, bool)> = BTreeMap::new();
        for (_, (tbl, cnt, has_par)) in table_stats_cache {
            let entry = table_stats.entry(tbl).or_insert((0, false));
            entry.0 += cnt;
            entry.1 |= has_par;
        }

        self.datasets.push(DirectDataset {
            dataset_id,
            source_name: source_name.to_owned(),
            search_rows,
            tabular_table: None,
            nested_stage: Some(NestedStageMeta {
                rec_rows,
                text_rows,
                num_rows,
                bool_rows,
                ts_rows,
                has_nested_children,
                table_stats,
                fields,
            }),
        });
        Ok(())
    }

    pub fn finish_into<W: Write>(mut self, mut out: W) -> io::Result<W> {
        out.write_all(DIRECT_LAKE_SCHEMA.as_bytes())?;
        out.write_all(NORM_FUNCTIONS.as_bytes())?;
        out.write_all(AUTO_INDEX_FN_SQL.as_bytes())?;

        // 1. Register datasets and create slim folio_search & folio_overflow partitions.
        writeln!(
            out,
            "COPY folio_datasets (dataset_id, source_name) FROM stdin;"
        )?;
        for ds in &self.datasets {
            write!(out, "{}\t", ds.dataset_id)?;
            write_copy_escaped(&mut out, &ds.source_name)?;
            out.write_all(b"\n")?;
        }
        out.write_all(b"\\.\n\n")?;

        for ds in &self.datasets {
            let d = ds.dataset_id;
            writeln!(
                out,
                "CREATE TABLE folio_search_d{d} PARTITION OF folio_search FOR VALUES IN ({d});"
            )?;
            writeln!(
                out,
                "CREATE TABLE folio_overflow_d{d} PARTITION OF folio_overflow FOR VALUES IN ({d});"
            )?;
        }
        out.write_all(b"\n")?;

        // 2. Populate folio_fields catalog.
        writeln!(
            out,
            "COPY folio_fields (field_id, dataset_id, table_name, field_path, path_hash, data_type, row_count, record_count) FROM stdin;"
        )?;
        for ds in &self.datasets {
            if let Some(ref tab) = ds.tabular_table {
                for col in &tab.columns {
                    write!(out, "{}\t{}\t", col.field_id, ds.dataset_id)?;
                    write_copy_escaped(&mut out, &tab.table_name)?;
                    out.write_all(b"\t")?;
                    write_copy_escaped(&mut out, &col.raw_name)?;
                    writeln!(
                        out,
                        "\t{}\t{}\t{}\t{}",
                        col.path_hash,
                        col.col_type.type_code(),
                        col.row_count,
                        tab.row_count
                    )?;
                }
            }
            if let Some(ref ns) = ds.nested_stage {
                for f in &ns.fields {
                    let rec_cnt = ns
                        .table_stats
                        .get(&f.table_name)
                        .map_or(f.row_count, |(c, _)| *c);
                    write!(out, "{}\t{}\t", f.field_id, ds.dataset_id)?;
                    write_copy_escaped(&mut out, &f.table_name)?;
                    out.write_all(b"\t")?;
                    write_copy_escaped(&mut out, &f.field_path)?;
                    writeln!(
                        out,
                        "\t{}\t{}\t{}\t{}",
                        f.path_hash, f.data_type, f.row_count, rec_cnt
                    )?;
                }
            }
        }
        out.write_all(b"\\.\n\n")?;
        writeln!(
            out,
            "CREATE INDEX folio_fields_tbl_path_idx ON folio_fields (table_name, field_path, data_type);\n"
        )?;

        // 3. Load slim `folio_search` partitions + build compact covering B-trees (20 B/entry!).
        for ds in &self.datasets {
            let d = ds.dataset_id;
            if ds.search_rows > 0 {
                writeln!(
                    out,
                    "COPY folio_search_d{d} (dataset_id, norm_hash, field_id, rid) FROM stdin;"
                )?;
                stream_file_into(&self.spool_path(d, "search"), &mut out)?;
                out.write_all(b"\\.\n")?;
                writeln!(
                    out,
                    "CREATE INDEX folio_search_d{d}_nh_idx ON folio_search_d{d} (norm_hash) INCLUDE (field_id, rid);"
                )?;
                writeln!(
                    out,
                    "CREATE INDEX folio_search_d{d}_fid_idx ON folio_search_d{d} (field_id, norm_hash);"
                )?;
            }
        }
        out.write_all(b"\n")?;

        // 4. Load direct-typed tabular datasets STRAIGHT into `lake.mat_<entity>` (ZERO EAV!).
        for ds in &self.datasets {
            let d = ds.dataset_id;
            if let Some(ref tab) = ds.tabular_table {
                let mat_name = format!("mat_{}", tab.rel_name);
                let q_mat = quote_ident(&mat_name);
                let q_view = quote_ident(&tab.rel_name);

                writeln!(out, "CREATE TABLE lake.{q_mat} (")?;
                writeln!(out, "    rid BIGINT NOT NULL,")?;
                writeln!(out, "    record_key UUID NOT NULL,")?;
                writeln!(out, "    parent_key UUID,")?;
                write!(out, "    root_key UUID NOT NULL")?;
                for col in &tab.columns {
                    writeln!(out, ",")?;
                    write!(
                        out,
                        "    {} {}",
                        quote_ident(&col.sql_name),
                        col.col_type.pg_type()
                    )?;
                }
                writeln!(out, "\n);")?;

                let mut copy_cols = vec![
                    "rid".to_owned(),
                    "record_key".to_owned(),
                    "parent_key".to_owned(),
                    "root_key".to_owned(),
                ];
                for col in &tab.columns {
                    copy_cols.push(quote_ident(&col.sql_name));
                }
                writeln!(
                    out,
                    "COPY lake.{q_mat} ({}) FROM stdin;",
                    copy_cols.join(", ")
                )?;
                stream_file_into(&self.spool_path(d, "typed"), &mut out)?;
                out.write_all(b"\\.\n")?;
                writeln!(
                    out,
                    "ALTER TABLE lake.{q_mat} ADD PRIMARY KEY (record_key);"
                )?;
                writeln!(
                    out,
                    "CREATE INDEX {} ON lake.{q_mat} (rid);",
                    quote_ident(&format!("{mat_name}_rid_idx"))
                )?;
                writeln!(out, "ANALYZE lake.{q_mat};")?;
                writeln!(
                    out,
                    "SELECT folio_auto_index('lake', {});",
                    sql_lit(&mat_name)
                )?;
                writeln!(out, "ANALYZE lake.{q_mat};")?;
                writeln!(
                    out,
                    "CREATE VIEW lake.{q_view} AS SELECT * FROM lake.{q_mat};"
                )?;
                writeln!(
                    out,
                    "INSERT INTO folio_entities (dataset_id, table_name, view_name, materialized, record_count, typed_columns, overflow_fields) VALUES ({d}, {}, {}, true, {}, {}, 0);\n",
                    sql_lit(&tab.table_name),
                    sql_lit(&format!("lake.{}", tab.rel_name)),
                    tab.row_count,
                    tab.columns.len()
                )?;
            }
        }

        // 5. Stage nested datasets -> materialize dense columns -> move rare fields to folio_overflow -> DROP staging!
        for i in 0..self.datasets.len() {
            if self.datasets[i].nested_stage.is_none() {
                continue;
            }
            let d = self.datasets[i].dataset_id;
            let ns = self.datasets[i].nested_stage.take().expect("nested stage");
            self.emit_nested_promotion(&mut out, d, &ns)?;
        }

        // 6. Emit LLM helper functions (`folio_attr`, `folio_search_global`, `folio_discover_joins`).
        out.write_all(DIRECT_LAKE_HELPERS.as_bytes())?;
        writeln!(
            out,
            "ANALYZE folio_datasets, folio_fields, folio_entities, folio_search, folio_overflow;\n"
        )?;

        out.flush()?;
        let _ = fs::remove_dir_all(&self.spool_dir);
        Ok(out)
    }

    fn emit_nested_promotion<W: Write>(
        &mut self,
        out: &mut W,
        d: i16,
        ns: &NestedStageMeta,
    ) -> io::Result<()> {
        writeln!(
            out,
            "-- Staging nested dataset d{d} (dropped immediately after promotion)"
        )?;
        writeln!(
            out,
            "CREATE TEMP TABLE _st_rec_{d} (rid BIGINT NOT NULL, record_key UUID NOT NULL, parent_key UUID, root_key UUID NOT NULL, table_name TEXT NOT NULL);"
        )?;
        writeln!(
            out,
            "CREATE TEMP TABLE _st_text_{d} (field_id INT NOT NULL, rid BIGINT NOT NULL, record_key UUID NOT NULL, val TEXT NOT NULL);"
        )?;
        writeln!(
            out,
            "CREATE TEMP TABLE _st_num_{d} (field_id INT NOT NULL, rid BIGINT NOT NULL, record_key UUID NOT NULL, val NUMERIC NOT NULL);"
        )?;
        writeln!(
            out,
            "CREATE TEMP TABLE _st_bool_{d} (field_id INT NOT NULL, rid BIGINT NOT NULL, record_key UUID NOT NULL, val BOOLEAN NOT NULL);"
        )?;
        writeln!(
            out,
            "CREATE TEMP TABLE _st_ts_{d} (field_id INT NOT NULL, rid BIGINT NOT NULL, record_key UUID NOT NULL, val TIMESTAMPTZ NOT NULL);"
        )?;

        if ns.rec_rows > 0 {
            writeln!(
                out,
                "COPY _st_rec_{d} (rid, record_key, parent_key, root_key, table_name) FROM stdin;"
            )?;
            stream_file_into(&self.spool_path(d, "s_rec"), out)?;
            out.write_all(b"\\.\n")?;
        }
        if ns.text_rows > 0 {
            writeln!(
                out,
                "COPY _st_text_{d} (field_id, rid, record_key, val) FROM stdin;"
            )?;
            stream_file_into(&self.spool_path(d, "s_text"), out)?;
            out.write_all(b"\\.\n")?;
            if ns.text_rows > 50_000 {
                writeln!(out, "CREATE INDEX ON _st_text_{d} (field_id);")?;
            }
        }
        if ns.num_rows > 0 {
            writeln!(
                out,
                "COPY _st_num_{d} (field_id, rid, record_key, val) FROM stdin;"
            )?;
            stream_file_into(&self.spool_path(d, "s_num"), out)?;
            out.write_all(b"\\.\n")?;
            if ns.num_rows > 50_000 {
                writeln!(out, "CREATE INDEX ON _st_num_{d} (field_id);")?;
            }
        }
        if ns.bool_rows > 0 {
            writeln!(
                out,
                "COPY _st_bool_{d} (field_id, rid, record_key, val) FROM stdin;"
            )?;
            stream_file_into(&self.spool_path(d, "s_bool"), out)?;
            out.write_all(b"\\.\n")?;
        }
        if ns.ts_rows > 0 {
            writeln!(
                out,
                "COPY _st_ts_{d} (field_id, rid, record_key, val) FROM stdin;"
            )?;
            stream_file_into(&self.spool_path(d, "s_ts"), out)?;
            out.write_all(b"\\.\n")?;
        }

        // Group fields by entity table_name.
        let mut by_entity: BTreeMap<&str, Vec<&NestedFieldMeta>> = BTreeMap::new();
        for f in &ns.fields {
            by_entity.entry(f.table_name.as_str()).or_default().push(f);
        }

        let mut overflow_text_fids: Vec<i32> = Vec::new();
        let mut overflow_num_fids: Vec<i32> = Vec::new();
        let mut overflow_bool_fids: Vec<i32> = Vec::new();
        let mut overflow_ts_fids: Vec<i32> = Vec::new();

        for (table_name, entity_fields) in by_entity {
            let (rec_count, has_parent_links) = ns
                .table_stats
                .get(table_name)
                .copied()
                .unwrap_or((0, false));
            if rec_count == 0 || entity_fields.is_empty() {
                continue;
            }

            let mut by_path: HashMap<&str, &NestedFieldMeta> = HashMap::new();
            for &f in &entity_fields {
                by_path
                    .entry(f.field_path.as_str())
                    .and_modify(|cur| {
                        if f.row_count > cur.row_count {
                            *cur = f;
                        }
                    })
                    .or_insert(f);
            }

            let mut cols: Vec<&NestedFieldMeta> = by_path.into_values().collect();
            cols.sort_by(|a, b| {
                b.row_count
                    .cmp(&a.row_count)
                    .then_with(|| a.field_path.cmp(&b.field_path))
            });

            let min_rows = ((rec_count as f64) * self.dense_fill_ratio).ceil() as u64;
            let selected: Vec<&NestedFieldMeta> = cols
                .iter()
                .copied()
                .filter(|f| f.row_count >= min_rows.max(1))
                .take(self.max_columns)
                .collect();
            let selected = if selected.is_empty() {
                cols.iter().copied().take(self.max_columns).collect()
            } else {
                selected
            };

            let promoted_fids: HashSet<i32> = selected.iter().map(|f| f.field_id).collect();
            let mut overflow_cnt = 0usize;
            for &f in &entity_fields {
                if !promoted_fids.contains(&f.field_id) {
                    overflow_cnt += 1;
                    match f.data_type {
                        0 => overflow_text_fids.push(f.field_id),
                        1 => overflow_num_fids.push(f.field_id),
                        2 => overflow_bool_fids.push(f.field_id),
                        3 => overflow_ts_fids.push(f.field_id),
                        _ => {}
                    }
                }
            }

            let base_rel =
                unique_pg_ident(&sanitize_pg_ident(table_name), &mut self.used_rel_names);
            let mat_name = format!("mat_{base_rel}");
            let q_mat = quote_ident(&mat_name);
            let q_view = quote_ident(&base_rel);

            let mut used_cols: HashSet<String> = HashSet::from([
                "rid".to_owned(),
                "record_key".to_owned(),
                "parent_key".to_owned(),
                "root_key".to_owned(),
            ]);
            let col_specs: Vec<(String, &NestedFieldMeta)> = selected
                .iter()
                .map(|&f| {
                    (
                        unique_pg_ident(&sanitize_pg_ident(&f.field_path), &mut used_cols),
                        f,
                    )
                })
                .collect();

            let pivot = build_stage_pivot_sql(d, table_name, &col_specs);
            writeln!(out, "CREATE TABLE lake.{q_mat} AS\n{pivot};")?;
            writeln!(
                out,
                "ALTER TABLE lake.{q_mat} ADD PRIMARY KEY (record_key);"
            )?;
            writeln!(
                out,
                "CREATE INDEX {} ON lake.{q_mat} (rid);",
                quote_ident(&format!("{mat_name}_rid_idx"))
            )?;
            if has_parent_links || ns.has_nested_children {
                writeln!(
                    out,
                    "CREATE INDEX {} ON lake.{q_mat} (parent_key);",
                    quote_ident(&format!("{mat_name}_pk_idx"))
                )?;
            }
            writeln!(out, "ANALYZE lake.{q_mat};")?;
            writeln!(
                out,
                "SELECT folio_auto_index('lake', {});",
                sql_lit(&mat_name)
            )?;
            writeln!(out, "ANALYZE lake.{q_mat};")?;
            writeln!(
                out,
                "CREATE VIEW lake.{q_view} AS SELECT * FROM lake.{q_mat};"
            )?;
            writeln!(
                out,
                "INSERT INTO folio_entities (dataset_id, table_name, view_name, materialized, record_count, typed_columns, overflow_fields) VALUES ({d}, {}, {}, true, {rec_count}, {}, {overflow_cnt});",
                sql_lit(table_name),
                sql_lit(&format!("lake.{base_rel}")),
                col_specs.len()
            )?;
        }

        // Copy ONLY rare unpromoted fields into `folio_overflow_d<d>`!
        let emit_overflow_copy = |out: &mut W, src: &str, fids: &[i32]| -> io::Result<()> {
            if fids.is_empty() {
                return Ok(());
            }
            let list = fids
                .iter()
                .map(i32::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            writeln!(
                out,
                "INSERT INTO folio_overflow_d{d} (dataset_id, rid, record_key, field_id, val) SELECT {d}, rid, record_key, field_id, val::text FROM {src} WHERE field_id IN ({list});"
            )
        };
        emit_overflow_copy(out, &format!("_st_text_{d}"), &overflow_text_fids)?;
        emit_overflow_copy(out, &format!("_st_num_{d}"), &overflow_num_fids)?;
        emit_overflow_copy(out, &format!("_st_bool_{d}"), &overflow_bool_fids)?;
        emit_overflow_copy(out, &format!("_st_ts_{d}"), &overflow_ts_fids)?;

        if !overflow_text_fids.is_empty()
            || !overflow_num_fids.is_empty()
            || !overflow_bool_fids.is_empty()
            || !overflow_ts_fids.is_empty()
        {
            writeln!(
                out,
                "CREATE INDEX folio_overflow_d{d}_rk_idx ON folio_overflow_d{d} (record_key, field_id);"
            )?;
            writeln!(
                out,
                "CREATE INDEX folio_overflow_d{d}_fid_idx ON folio_overflow_d{d} (field_id, record_key);"
            )?;
        }

        // Drop staging tables immediately: ZERO lingering EAV storage!
        writeln!(
            out,
            "DROP TABLE _st_rec_{d}, _st_text_{d}, _st_num_{d}, _st_bool_{d}, _st_ts_{d};\n"
        )?;
        Ok(())
    }

    /// Emits a fast transactional **incremental delta upsert** script for a CSV/TSV file against
    /// an already-loaded `DirectLakeWriter` PostgreSQL database (inserts new rows, updates changed
    /// rows by stable `record_key`, and refreshes matching slim `folio_search` entries in ms).
    pub fn write_delimited_delta<R: BufRead, W: Write>(
        source_name: &str,
        mut reader: R,
        delimiter: u8,
        null_sentinel: Option<&str>,
        row_offset: u64,
        mut out: W,
    ) -> io::Result<u64> {
        let table_name = to_snake_case(source_name);
        let rel_name = sanitize_pg_ident(&table_name);
        let mat_name = format!("mat_{rel_name}");
        let q_mat = quote_ident(&mat_name);
        let tmp_name = format!("_delta_{rel_name}");
        let q_tmp = quote_ident(&tmp_name);

        let root_steps = [Part::Source(source_name.to_owned())];
        let root_key = hash::record_key(None, &root_steps, None);
        let root_hex = hash::key_hex(&root_key);

        let mut rows: Vec<Vec<String>> = Vec::new();
        let mut headers: Vec<String> = Vec::new();
        let mut line_str = String::new();
        let mut raw_buf = Vec::with_capacity(4096);
        let mut first_row = true;

        if delimiter == b'\t' {
            while reader.read_line(&mut line_str)? > 0 {
                let t = line_str.trim_end_matches(['\r', '\n']);
                if first_row {
                    let clean = t.strip_prefix('\u{feff}').unwrap_or(t);
                    headers = clean.split('\t').map(|s| s.trim().to_owned()).collect();
                    first_row = false;
                } else if !t.is_empty() {
                    rows.push(t.split('\t').map(str::to_owned).collect());
                }
                line_str.clear();
            }
        } else {
            let mut row = Vec::new();
            let mut csv = StreamingCsvReader::new(&mut reader, delimiter);
            while csv.read_row(&mut row, &mut raw_buf)? {
                if row.is_empty() || (row.len() == 1 && row[0].is_empty()) {
                    continue;
                }
                if first_row {
                    if let Some(f) = row.first_mut()
                        && let Some(s) = f.strip_prefix('\u{feff}')
                    {
                        *f = s.to_owned();
                    }
                    headers = row.iter().map(|s| s.trim().to_owned()).collect();
                    first_row = false;
                } else {
                    rows.push(std::mem::take(&mut row));
                }
            }
        }

        let mut used_cols: HashSet<String> = HashSet::from([
            "rid".to_owned(),
            "record_key".to_owned(),
            "parent_key".to_owned(),
            "root_key".to_owned(),
        ]);
        let sql_cols: Vec<String> = headers
            .iter()
            .map(|h| unique_pg_ident(&sanitize_pg_ident(&to_snake_case(h)), &mut used_cols))
            .collect();

        let row_record_type = [Part::Source(source_name.to_owned()), Part::Items];
        let col_path_hashes: Vec<i64> = headers
            .iter()
            .map(|h| hash::path_hash(&row_record_type, &[Part::Key(h.clone())]))
            .collect();
        let search_tmp = format!("_delta_search_{rel_name}");
        let q_search_tmp = quote_ident(&search_tmp);

        writeln!(out, "BEGIN;")?;
        writeln!(
            out,
            "CREATE TEMP TABLE {q_tmp} (LIKE lake.{q_mat}) ON COMMIT DROP;"
        )?;
        writeln!(
            out,
            "CREATE TEMP TABLE {q_search_tmp} (path_hash BIGINT NOT NULL, norm_hash BIGINT NOT NULL, rid BIGINT NOT NULL) ON COMMIT DROP;"
        )?;

        let mut all_cols = vec![
            "rid".to_owned(),
            "record_key".to_owned(),
            "parent_key".to_owned(),
            "root_key".to_owned(),
        ];
        for c in &sql_cols {
            all_cols.push(quote_ident(c));
        }
        let mut search_entries: Vec<(i64, i64, i64)> = Vec::new();
        writeln!(out, "COPY {q_tmp} ({}) FROM stdin;", all_cols.join(", "))?;
        for (i, r) in rows.iter().enumerate() {
            let idx = row_offset + i as u64;
            let rec_key = hash::record_key(Some(&root_key), &[], Some(idx));
            let rec_hex_bytes = hash::key_hex_bytes(&rec_key);
            let rec_hex = std::str::from_utf8(&rec_hex_bytes).expect("ascii hex");
            let rid = hash::record_rid_from_hex(rec_hex);
            write!(out, "{rid}\t{rec_hex}\t{root_hex}\t{root_hex}")?;
            for (ci, &path_hash) in col_path_hashes.iter().enumerate().take(sql_cols.len()) {
                out.write_all(b"\t")?;
                let val = r.get(ci).map_or("", String::as_str);
                if val.is_empty() || null_sentinel.is_some_and(|n| val == n) {
                    out.write_all(b"\\N")?;
                } else {
                    write_copy_escaped(&mut out, val)?;
                    if !val.is_empty() && val.len() <= 256 {
                        search_entries.push((path_hash, crate::norm_value_hash(val), rid));
                    }
                }
            }
            out.write_all(b"\n")?;
        }
        out.write_all(b"\\.\n")?;

        if !search_entries.is_empty() {
            writeln!(
                out,
                "COPY {q_search_tmp} (path_hash, norm_hash, rid) FROM stdin;"
            )?;
            for (ph, nh, rid) in &search_entries {
                writeln!(out, "{ph}\t{nh}\t{rid}")?;
            }
            out.write_all(b"\\.\n")?;
        }

        let update_set = sql_cols
            .iter()
            .map(|c| {
                let q = quote_ident(c);
                format!("{q} = EXCLUDED.{q}")
            })
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(
            out,
            "INSERT INTO lake.{q_mat} ({cols}) SELECT {cols} FROM {q_tmp} ON CONFLICT (record_key) DO UPDATE SET {update_set};",
            cols = all_cols.join(", ")
        )?;
        if !search_entries.is_empty() {
            writeln!(
                out,
                "INSERT INTO folio_search (dataset_id, norm_hash, field_id, rid)\nSELECT f.dataset_id, ds.norm_hash, f.field_id, ds.rid\nFROM {q_search_tmp} ds\nJOIN folio_datasets d ON d.source_name = {}\nJOIN folio_fields f ON f.dataset_id = d.dataset_id AND f.path_hash = ds.path_hash;",
                sql_lit(source_name)
            )?;
        }
        writeln!(out, "COMMIT;")?;
        out.flush()?;
        Ok(rows.len() as u64)
    }
}

fn build_stage_pivot_sql(d: i16, table_name: &str, cols: &[(String, &NestedFieldMeta)]) -> String {
    let text_cols: Vec<_> = cols.iter().filter(|(_, f)| f.data_type == 0).collect();
    let num_cols: Vec<_> = cols.iter().filter(|(_, f)| f.data_type == 1).collect();
    let bool_cols: Vec<_> = cols.iter().filter(|(_, f)| f.data_type == 2).collect();
    let ts_cols: Vec<_> = cols.iter().filter(|(_, f)| f.data_type == 3).collect();

    let type_count = usize::from(!text_cols.is_empty())
        + usize::from(!num_cols.is_empty())
        + usize::from(!bool_cols.is_empty())
        + usize::from(!ts_cols.is_empty());
    let join_kw = if type_count == 1 { "JOIN" } else { "LEFT JOIN" };

    let mut ctes = Vec::new();
    let mut joins = Vec::new();
    let mut checks = Vec::new();
    let mut selects = vec![
        "    r.rid".to_owned(),
        "    r.record_key".to_owned(),
        "    r.parent_key".to_owned(),
        "    r.root_key".to_owned(),
    ];

    let join_fids = |xs: &[&(String, &NestedFieldMeta)]| -> String {
        xs.iter()
            .map(|(_, f)| f.field_id.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };

    if !text_cols.is_empty() {
        let proj = text_cols
            .iter()
            .map(|(c, f)| {
                format!(
                    "        max(val) FILTER (WHERE field_id = {}) AS {}",
                    f.field_id,
                    quote_ident(c)
                )
            })
            .collect::<Vec<_>>()
            .join(",\n");
        ctes.push(format!(
            "t_piv AS (\n    SELECT record_key,\n{proj}\n    FROM _st_text_{d}\n    WHERE field_id IN ({})\n    GROUP BY record_key\n)",
            join_fids(&text_cols)
        ));
        joins.push(format!(
            "{join_kw} t_piv ON t_piv.record_key = r.record_key"
        ));
        checks.push("t_piv.record_key IS NOT NULL");
        for (c, _) in &text_cols {
            selects.push(format!("    t_piv.{}", quote_ident(c)));
        }
    }
    if !num_cols.is_empty() {
        let proj = num_cols
            .iter()
            .map(|(c, f)| {
                format!(
                    "        max(val) FILTER (WHERE field_id = {}) AS {}",
                    f.field_id,
                    quote_ident(c)
                )
            })
            .collect::<Vec<_>>()
            .join(",\n");
        ctes.push(format!(
            "n_piv AS (\n    SELECT record_key,\n{proj}\n    FROM _st_num_{d}\n    WHERE field_id IN ({})\n    GROUP BY record_key\n)",
            join_fids(&num_cols)
        ));
        joins.push(format!(
            "{join_kw} n_piv ON n_piv.record_key = r.record_key"
        ));
        checks.push("n_piv.record_key IS NOT NULL");
        for (c, _) in &num_cols {
            selects.push(format!("    n_piv.{}", quote_ident(c)));
        }
    }
    if !bool_cols.is_empty() {
        let proj = bool_cols
            .iter()
            .map(|(c, f)| {
                format!(
                    "        bool_or(val) FILTER (WHERE field_id = {}) AS {}",
                    f.field_id,
                    quote_ident(c)
                )
            })
            .collect::<Vec<_>>()
            .join(",\n");
        ctes.push(format!(
            "b_piv AS (\n    SELECT record_key,\n{proj}\n    FROM _st_bool_{d}\n    WHERE field_id IN ({})\n    GROUP BY record_key\n)",
            join_fids(&bool_cols)
        ));
        joins.push(format!(
            "{join_kw} b_piv ON b_piv.record_key = r.record_key"
        ));
        checks.push("b_piv.record_key IS NOT NULL");
        for (c, _) in &bool_cols {
            selects.push(format!("    b_piv.{}", quote_ident(c)));
        }
    }
    if !ts_cols.is_empty() {
        let proj = ts_cols
            .iter()
            .map(|(c, f)| {
                format!(
                    "        max(val) FILTER (WHERE field_id = {}) AS {}",
                    f.field_id,
                    quote_ident(c)
                )
            })
            .collect::<Vec<_>>()
            .join(",\n");
        ctes.push(format!(
            "ts_piv AS (\n    SELECT record_key,\n{proj}\n    FROM _st_ts_{d}\n    WHERE field_id IN ({})\n    GROUP BY record_key\n)",
            join_fids(&ts_cols)
        ));
        joins.push(format!(
            "{join_kw} ts_piv ON ts_piv.record_key = r.record_key"
        ));
        checks.push("ts_piv.record_key IS NOT NULL");
        for (c, _) in &ts_cols {
            selects.push(format!("    ts_piv.{}", quote_ident(c)));
        }
    }

    let non_empty = if type_count > 1 {
        format!("\n  AND ({})", checks.join(" OR "))
    } else {
        String::new()
    };

    format!(
        "WITH {}\nSELECT\n{}\nFROM _st_rec_{d} r\n{}\nWHERE r.table_name = {}{non_empty}",
        ctes.join(",\n"),
        selects.join(",\n"),
        joins.join("\n"),
        sql_lit(table_name)
    )
}

fn stream_file_into<W: Write>(path: &Path, out: &mut W) -> io::Result<()> {
    let mut reader = BufReader::with_capacity(256 * 1024, File::open(path)?);
    io::copy(&mut reader, out)?;
    Ok(())
}

const DIRECT_LAKE_SCHEMA: &str = "\
DROP SCHEMA IF EXISTS lake CASCADE;\n\
DROP TABLE IF EXISTS folio_search, folio_overflow, folio_entities, folio_fields, folio_datasets CASCADE;\n\
DROP FUNCTION IF EXISTS folio_discover_joins(DOUBLE PRECISION, INT);\n\
DROP FUNCTION IF EXISTS folio_discover_joins(DOUBLE PRECISION, INT, BOOLEAN);\n\
DROP FUNCTION IF EXISTS folio_search_global(TEXT);\n\
DROP FUNCTION IF EXISTS folio_attr(UUID, TEXT);\n\
CREATE SCHEMA lake;\n\
\n\
CREATE TABLE folio_datasets (\n\
    dataset_id SMALLINT PRIMARY KEY,\n\
    source_name TEXT UNIQUE NOT NULL,\n\
    loaded_at TIMESTAMPTZ NOT NULL DEFAULT now()\n\
);\n\
\n\
CREATE TABLE folio_fields (\n\
    field_id INT PRIMARY KEY,\n\
    dataset_id SMALLINT NOT NULL REFERENCES folio_datasets(dataset_id),\n\
    table_name TEXT NOT NULL,\n\
    field_path TEXT NOT NULL,\n\
    path_hash BIGINT NOT NULL,\n\
    data_type SMALLINT NOT NULL,\n\
    row_count BIGINT NOT NULL,\n\
    record_count BIGINT NOT NULL\n\
);\n\
\n\
CREATE TABLE folio_entities (\n\
    dataset_id SMALLINT NOT NULL REFERENCES folio_datasets(dataset_id),\n\
    table_name TEXT NOT NULL,\n\
    view_name TEXT NOT NULL,\n\
    materialized BOOLEAN NOT NULL,\n\
    record_count BIGINT NOT NULL,\n\
    typed_columns INT NOT NULL,\n\
    overflow_fields INT NOT NULL,\n\
    PRIMARY KEY (dataset_id, table_name)\n\
);\n\
\n\
CREATE TABLE folio_search (\n\
    dataset_id SMALLINT NOT NULL,\n\
    norm_hash BIGINT NOT NULL,\n\
    field_id INT NOT NULL,\n\
    rid BIGINT NOT NULL\n\
) PARTITION BY LIST (dataset_id);\n\
\n\
CREATE TABLE folio_overflow (\n\
    dataset_id SMALLINT NOT NULL,\n\
    rid BIGINT NOT NULL,\n\
    record_key UUID NOT NULL,\n\
    field_id INT NOT NULL,\n\
    val TEXT NOT NULL\n\
) PARTITION BY LIST (dataset_id);\n\
\n\
CREATE OR REPLACE FUNCTION folio_h64(TEXT) RETURNS BIGINT\n\
LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE\n\
AS $$ SELECT ('x' || encode(substr(sha256(convert_to($1, 'UTF8')), 1, 8), 'hex'))::bit(64)::bigint $$;\n\
\n\
CREATE OR REPLACE FUNCTION folio_norm_h64(TEXT) RETURNS BIGINT\n\
LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE\n\
AS $$ SELECT folio_h64(regexp_replace(lower(btrim($1)), E'\\\\s+', ' ', 'g')) $$;\n\n";

const DIRECT_LAKE_HELPERS: &str = "\
CREATE OR REPLACE FUNCTION folio_attr(p_record_key UUID, p_field_path TEXT) RETURNS TEXT\n\
LANGUAGE sql STABLE AS $$\n\
    SELECT o.val\n\
    FROM folio_overflow o\n\
    JOIN folio_fields f ON f.field_id = o.field_id\n\
    WHERE o.record_key = p_record_key AND f.field_path = p_field_path\n\
    LIMIT 1\n\
$$;\n\
\n\
CREATE OR REPLACE FUNCTION folio_search_global(p_query TEXT)\n\
RETURNS TABLE (dataset_id SMALLINT, table_name TEXT, field_path TEXT, hit_count BIGINT)\n\
LANGUAGE sql STABLE AS $$\n\
    SELECT f.dataset_id, f.table_name, f.field_path, count(*) AS hit_count\n\
    FROM folio_search s\n\
    JOIN folio_fields f ON f.field_id = s.field_id\n\
    WHERE s.norm_hash = folio_norm_h64(p_query)\n\
    GROUP BY f.dataset_id, f.table_name, f.field_path\n\
    ORDER BY hit_count DESC\n\
$$;\n\
\n\
CREATE OR REPLACE FUNCTION folio_discover_joins(\n\
    min_overlap DOUBLE PRECISION DEFAULT 0.25,\n\
    sample_cap INT DEFAULT 3000,\n\
    cross_dataset_only BOOLEAN DEFAULT true\n\
)\n\
RETURNS TABLE (\n\
    left_table TEXT,\n\
    left_field TEXT,\n\
    right_table TEXT,\n\
    right_field TEXT,\n\
    shared_keys BIGINT,\n\
    overlap_ratio DOUBLE PRECISION,\n\
    jaccard DOUBLE PRECISION\n\
) LANGUAGE sql STABLE AS $$\n\
    WITH candidate_fields AS (\n\
        SELECT field_id, dataset_id, table_name, field_path, data_type\n\
        FROM folio_fields\n\
        WHERE data_type IN (0, 1)\n\
          AND row_count >= 20\n\
          AND field_path NOT IN ('value', '$text')\n\
    ),\n\
    sampled AS (\n\
        SELECT cf.field_id, cf.dataset_id, cf.table_name, cf.field_path, cf.data_type, s.norm_hash\n\
        FROM candidate_fields cf\n\
        CROSS JOIN LATERAL (\n\
            SELECT DISTINCT norm_hash FROM (\n\
                SELECT norm_hash FROM folio_search\n\
                WHERE dataset_id = cf.dataset_id AND field_id = cf.field_id\n\
                LIMIT sample_cap * 3\n\
            ) t\n\
            LIMIT sample_cap\n\
        ) s\n\
    ),\n\
    field_card AS (\n\
        SELECT field_id, dataset_id, table_name, field_path, data_type, count(*) AS card\n\
        FROM sampled\n\
        GROUP BY field_id, dataset_id, table_name, field_path, data_type\n\
        HAVING count(*) >= 20\n\
    ),\n\
    pairs AS (\n\
        SELECT a.field_id AS fa, b.field_id AS fb, count(*) AS shared\n\
        FROM sampled a\n\
        JOIN sampled b ON a.norm_hash = b.norm_hash AND a.field_id < b.field_id\n\
        WHERE a.table_name <> b.table_name\n\
          AND (NOT cross_dataset_only OR a.dataset_id <> b.dataset_id)\n\
        GROUP BY a.field_id, b.field_id\n\
        HAVING count(*) >= 20\n\
    )\n\
    SELECT\n\
        ca.table_name AS left_table,\n\
        ca.field_path AS left_field,\n\
        cb.table_name AS right_table,\n\
        cb.field_path AS right_field,\n\
        p.shared AS shared_keys,\n\
        round((p.shared::double precision / least(ca.card, cb.card))::numeric, 3)::double precision AS overlap_ratio,\n\
        round((p.shared::double precision / (ca.card + cb.card - p.shared))::numeric, 3)::double precision AS jaccard\n\
    FROM pairs p\n\
    JOIN field_card ca ON ca.field_id = p.fa\n\
    JOIN field_card cb ON cb.field_id = p.fb\n\
    WHERE p.shared::double precision / least(ca.card, cb.card) >= min_overlap\n\
      AND (\n\
        (ca.data_type = 0 AND cb.data_type = 0)\n\
        OR (p.shared::double precision / (ca.card + cb.card - p.shared) >= 0.15 AND p.shared >= 100)\n\
      )\n\
    ORDER BY\n\
        (p.shared::double precision / (ca.card + cb.card - p.shared)) * ln(1 + p.shared) DESC,\n\
        p.shared DESC\n\
    LIMIT 30;\n\
$$;\n\n";

// =========================================================================
// PHASE 2: DIRECT ZSTD PARQUET EMITTER + PG 19 / DUCKDB HTAP BOOTSTRAP
// =========================================================================
#[cfg(feature = "parquet")]
pub mod parquet_out {
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::fs::{self, File};
    use std::io::{self, BufRead, BufWriter, Write};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use arrow_array::builder::{BooleanBuilder, Float64Builder, Int64Builder, StringBuilder};
    use arrow_array::{ArrayRef, RecordBatch};
    use arrow_schema::{DataType as ArrowType, Field, Schema};
    use parquet::arrow::ArrowWriter;
    use parquet::basic::{Compression, ZstdLevel};
    use parquet::file::properties::WriterProperties;
    use serde::Serialize;

    use crate::hash::{self, Part};
    use crate::lake::{LakeColType, TabularColState, should_index_search};
    use crate::mapper::{StreamingCsvReader, to_snake_case};
    use crate::sql::{
        AUTO_INDEX_FN_SQL, NORM_FUNCTIONS, clean_name_cow, is_iso8601_timestamp, quote_ident,
        sanitize_pg_ident, sql_lit, unique_pg_ident,
    };
    use crate::{DataType, LeafRef};

    const BATCH_ROWS: usize = 65_536;

    #[derive(Serialize)]
    struct CatalogEntity {
        dataset_id: i16,
        source_name: String,
        entity_name: String,
        parquet_file: String,
        row_count: u64,
        columns: Vec<CatalogColumn>,
    }

    #[derive(Serialize)]
    struct CatalogColumn {
        field_id: i32,
        name: String,
        col_type: &'static str,
        non_null_rows: u64,
    }

    /// Streams CSV/TSV/JSON/GeoJSON/JSONL/XML directly into ZSTD-compressed typed Parquet files
    /// + a slim PostgreSQL 19 Hot Delta & Search SQL script + a DuckDB 2.0 HTAP view script.
    pub struct ParquetLakeWriter {
        out_dir: PathBuf,
        datasets: Vec<(i16, String)>,
        entities: Vec<CatalogEntity>,
        next_field_id: i32,
        used_rel_names: HashSet<String>,
        search_spool_path: PathBuf,
        search_writer: BufWriter<File>,
        search_rows_by_ds: HashMap<i16, u64>,
    }

    impl ParquetLakeWriter {
        pub fn new(out_dir: &Path) -> io::Result<Self> {
            fs::create_dir_all(out_dir)?;
            let search_spool_path = out_dir.join("_folio_search.tsv");
            let search_writer =
                BufWriter::with_capacity(256 * 1024, File::create(&search_spool_path)?);
            Ok(Self {
                out_dir: out_dir.to_owned(),
                datasets: Vec::new(),
                entities: Vec::new(),
                next_field_id: 1,
                used_rel_names: HashSet::new(),
                search_spool_path,
                search_writer,
                search_rows_by_ds: HashMap::new(),
            })
        }

        fn alloc_ds(&mut self, source_name: &str) -> io::Result<i16> {
            let id = i16::try_from(self.datasets.len() + 1)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many datasets"))?;
            self.datasets.push((id, source_name.to_owned()));
            Ok(id)
        }

        fn writer_props() -> WriterProperties {
            WriterProperties::builder()
                .set_compression(Compression::ZSTD(
                    ZstdLevel::try_new(3).expect("valid zstd level"),
                ))
                .build()
        }

        /// Streams a CSV/TSV file directly into `<out_dir>/<entity>.parquet` (ZSTD-compressed)
        /// in 65,536-row Arrow RecordBatches (O(1) RAM!) while recording slim `folio_search` rows.
        pub fn ingest_delimited<R: BufRead>(
            &mut self,
            source_name: &str,
            mut reader: R,
            delimiter: u8,
            null_sentinel: Option<&str>,
        ) -> io::Result<u64> {
            const SAMPLE_ROWS: usize = 4_096;

            let dataset_id = self.alloc_ds(source_name)?;
            let table_name = to_snake_case(source_name);
            let rel_name =
                unique_pg_ident(&sanitize_pg_ident(&table_name), &mut self.used_rel_names);

            let root_steps = [Part::Source(source_name.to_owned())];
            let root_key = hash::record_key(None, &root_steps, None);
            let root_hex = hash::key_hex(&root_key);

            let mut headers: Vec<String> = Vec::new();
            let mut col_states: Vec<TabularColState> = Vec::new();
            let mut sample_buf: Vec<Vec<String>> = Vec::with_capacity(SAMPLE_ROWS.min(1024));
            let mut inferred = false;
            let mut first_row = true;
            let mut row_index = 0u64;

            let mut col_names: Vec<String> = Vec::new();
            let mut col_types: Vec<LakeColType> = Vec::new();
            let mut col_fids: Vec<i32> = Vec::new();
            let mut col_counts: Vec<u64> = Vec::new();
            let mut pq_writer: Option<ArrowWriter<File>> = None;
            let mut batch_buf: Option<TypedBatchBuilder> = None;
            let pq_file_name = format!("{rel_name}.parquet");
            let pq_path = self.out_dir.join(&pq_file_name);

            let init_arrow = |headers: &[String],
                              col_states: &[TabularColState],
                              next_fid: &mut i32,
                              col_names: &mut Vec<String>,
                              col_types: &mut Vec<LakeColType>,
                              col_fids: &mut Vec<i32>,
                              col_counts: &mut Vec<u64>,
                              pq_writer: &mut Option<ArrowWriter<File>>,
                              batch_buf: &mut Option<TypedBatchBuilder>|
             -> io::Result<()> {
                let mut used: HashSet<String> = HashSet::from([
                    "rid".to_owned(),
                    "record_key".to_owned(),
                    "parent_key".to_owned(),
                    "root_key".to_owned(),
                ]);
                for (i, raw) in headers.iter().enumerate() {
                    let name = unique_pg_ident(&sanitize_pg_ident(&to_snake_case(raw)), &mut used);
                    col_names.push(name);
                    col_types.push(col_states[i].finalize());
                    col_fids.push(*next_fid);
                    *next_fid += 1;
                    col_counts.push(0);
                }
                let schema = build_arrow_schema(col_names, col_types);
                let file = File::create(&pq_path)?;
                let writer = ArrowWriter::try_new(file, schema.clone(), Some(Self::writer_props()))
                    .map_err(io::Error::other)?;
                *pq_writer = Some(writer);
                *batch_buf = Some(TypedBatchBuilder::new(schema, col_types));
                Ok(())
            };

            let mut line_str = String::new();
            let mut raw_buf = Vec::with_capacity(4096);

            let push_row = |batch: &mut TypedBatchBuilder,
                            pq_w: &mut ArrowWriter<File>,
                            search_w: &mut BufWriter<File>,
                            search_cnt: &mut u64,
                            col_types: &[LakeColType],
                            col_fids: &[i32],
                            col_counts: &mut [u64],
                            row_idx: u64,
                            cells: &[&str]|
             -> io::Result<()> {
                let rec_key = hash::record_key(Some(&root_key), &[], Some(row_idx));
                let rec_hex_bytes = hash::key_hex_bytes(&rec_key);
                let rec_hex = std::str::from_utf8(&rec_hex_bytes).expect("ascii hex");
                let rid = hash::record_rid_from_hex(rec_hex);
                batch.push_row(
                    rid,
                    rec_hex,
                    Some(&root_hex),
                    &root_hex,
                    cells,
                    col_types,
                    null_sentinel,
                    col_counts,
                );
                for (ci, &ct) in col_types.iter().enumerate() {
                    let v = cells.get(ci).copied().unwrap_or("");
                    if !v.is_empty()
                        && !null_sentinel.is_some_and(|n| v == n)
                        && should_index_search(ct, v)
                    {
                        let nh = crate::norm_value_hash(v);
                        writeln!(search_w, "{dataset_id}\t{nh}\t{}\t{rid}", col_fids[ci])?;
                        *search_cnt += 1;
                    }
                }
                if batch.len >= BATCH_ROWS {
                    let rb = batch.finish_batch()?;
                    pq_w.write(&rb).map_err(io::Error::other)?;
                }
                Ok(())
            };

            let mut search_cnt = 0u64;

            if delimiter == b'\t' {
                while reader.read_line(&mut line_str)? > 0 {
                    let t = line_str.trim_end_matches(['\r', '\n']);
                    if first_row {
                        let clean = t.strip_prefix('\u{feff}').unwrap_or(t);
                        headers = clean.split('\t').map(|s| s.trim().to_owned()).collect();
                        col_states = vec![TabularColState::Unknown; headers.len()];
                        first_row = false;
                    } else if !t.is_empty() {
                        if !inferred {
                            let owned: Vec<String> = t.split('\t').map(str::to_owned).collect();
                            for (ci, cell) in owned.iter().enumerate() {
                                if ci < col_states.len()
                                    && !cell.is_empty()
                                    && !null_sentinel.is_some_and(|n| cell == n)
                                {
                                    col_states[ci].observe(cell);
                                }
                            }
                            sample_buf.push(owned);
                            if sample_buf.len() >= SAMPLE_ROWS {
                                inferred = true;
                                init_arrow(
                                    &headers,
                                    &col_states,
                                    &mut self.next_field_id,
                                    &mut col_names,
                                    &mut col_types,
                                    &mut col_fids,
                                    &mut col_counts,
                                    &mut pq_writer,
                                    &mut batch_buf,
                                )?;
                                for buf_row in sample_buf.drain(..) {
                                    let refs: Vec<&str> =
                                        buf_row.iter().map(String::as_str).collect();
                                    push_row(
                                        batch_buf.as_mut().unwrap(),
                                        pq_writer.as_mut().unwrap(),
                                        &mut self.search_writer,
                                        &mut search_cnt,
                                        &col_types,
                                        &col_fids,
                                        &mut col_counts,
                                        row_index,
                                        &refs,
                                    )?;
                                    row_index += 1;
                                }
                            }
                        } else {
                            let refs: Vec<&str> = t.split('\t').collect();
                            push_row(
                                batch_buf.as_mut().unwrap(),
                                pq_writer.as_mut().unwrap(),
                                &mut self.search_writer,
                                &mut search_cnt,
                                &col_types,
                                &col_fids,
                                &mut col_counts,
                                row_index,
                                &refs,
                            )?;
                            row_index += 1;
                        }
                    }
                    line_str.clear();
                }
            } else {
                let mut row = Vec::new();
                let mut csv = StreamingCsvReader::new(&mut reader, delimiter);
                while csv.read_row(&mut row, &mut raw_buf)? {
                    if row.is_empty() || (row.len() == 1 && row[0].is_empty()) {
                        continue;
                    }
                    if first_row {
                        if let Some(f) = row.first_mut()
                            && let Some(s) = f.strip_prefix('\u{feff}')
                        {
                            *f = s.to_owned();
                        }
                        headers = row.iter().map(|s| s.trim().to_owned()).collect();
                        col_states = vec![TabularColState::Unknown; headers.len()];
                        first_row = false;
                        continue;
                    }
                    if !inferred {
                        for (ci, cell) in row.iter().enumerate() {
                            if ci < col_states.len()
                                && !cell.is_empty()
                                && !null_sentinel.is_some_and(|n| cell == n)
                            {
                                col_states[ci].observe(cell);
                            }
                        }
                        sample_buf.push(std::mem::take(&mut row));
                        if sample_buf.len() >= SAMPLE_ROWS {
                            inferred = true;
                            init_arrow(
                                &headers,
                                &col_states,
                                &mut self.next_field_id,
                                &mut col_names,
                                &mut col_types,
                                &mut col_fids,
                                &mut col_counts,
                                &mut pq_writer,
                                &mut batch_buf,
                            )?;
                            for buf_row in sample_buf.drain(..) {
                                let refs: Vec<&str> = buf_row.iter().map(String::as_str).collect();
                                push_row(
                                    batch_buf.as_mut().unwrap(),
                                    pq_writer.as_mut().unwrap(),
                                    &mut self.search_writer,
                                    &mut search_cnt,
                                    &col_types,
                                    &col_fids,
                                    &mut col_counts,
                                    row_index,
                                    &refs,
                                )?;
                                row_index += 1;
                            }
                        }
                    } else {
                        let refs: Vec<&str> = row.iter().map(String::as_str).collect();
                        push_row(
                            batch_buf.as_mut().unwrap(),
                            pq_writer.as_mut().unwrap(),
                            &mut self.search_writer,
                            &mut search_cnt,
                            &col_types,
                            &col_fids,
                            &mut col_counts,
                            row_index,
                            &refs,
                        )?;
                        row_index += 1;
                    }
                }
            }

            if !inferred && !headers.is_empty() {
                init_arrow(
                    &headers,
                    &col_states,
                    &mut self.next_field_id,
                    &mut col_names,
                    &mut col_types,
                    &mut col_fids,
                    &mut col_counts,
                    &mut pq_writer,
                    &mut batch_buf,
                )?;
                for buf_row in sample_buf.drain(..) {
                    let refs: Vec<&str> = buf_row.iter().map(String::as_str).collect();
                    push_row(
                        batch_buf.as_mut().unwrap(),
                        pq_writer.as_mut().unwrap(),
                        &mut self.search_writer,
                        &mut search_cnt,
                        &col_types,
                        &col_fids,
                        &mut col_counts,
                        row_index,
                        &refs,
                    )?;
                    row_index += 1;
                }
            }

            if let (Some(mut batch), Some(mut writer)) = (batch_buf, pq_writer) {
                if batch.len > 0 {
                    let rb = batch.finish_batch()?;
                    writer.write(&rb).map_err(io::Error::other)?;
                }
                writer.close().map_err(io::Error::other)?;
            }

            *self.search_rows_by_ds.entry(dataset_id).or_insert(0) += search_cnt;
            let catalog_cols = col_names
                .into_iter()
                .enumerate()
                .map(|(i, name)| CatalogColumn {
                    field_id: col_fids[i],
                    name,
                    col_type: col_types[i].pg_type(),
                    non_null_rows: col_counts[i],
                })
                .collect();
            self.entities.push(CatalogEntity {
                dataset_id,
                source_name: source_name.to_owned(),
                entity_name: rel_name,
                parquet_file: pq_file_name,
                row_count: row_index,
                columns: catalog_cols,
            });
            Ok(row_index)
        }

        /// Ingests a nested/semi-structured source (XML, JSON, GeoJSON, JSONL) directly into
        /// one ZSTD Parquet file per inferred entity!
        pub fn ingest_nested<F>(&mut self, source_name: &str, stream_fn: F) -> io::Result<()>
        where
            F: FnOnce(&mut dyn FnMut(LeafRef<'_>) -> io::Result<()>) -> io::Result<()>,
        {
            let dataset_id = self.alloc_ds(source_name)?;

            struct RecRow {
                rid: i64,
                record_key: String,
                parent_key: Option<String>,
                root_key: String,
                vals: Vec<(usize, String)>,
            }
            struct EntityBuf {
                fields: Vec<(String, LakeColType, u64)>,
                field_idx: HashMap<String, usize>,
                records: Vec<RecRow>,
                rec_idx: HashMap<String, usize>,
            }

            let mut entities: BTreeMap<String, EntityBuf> = BTreeMap::new();
            let mut rec_meta: HashMap<String, (i64, Option<String>, String)> = HashMap::new();

            {
                let mut on_leaf = |leaf: LeafRef<'_>| -> io::Result<()> {
                    let rid = hash::record_rid_from_hex(leaf.key);
                    if leaf.name == "_tree" {
                        rec_meta.entry(leaf.key.to_owned()).or_insert_with(|| {
                            (
                                rid,
                                leaf.parent_key.map(str::to_owned),
                                leaf.root_key.to_owned(),
                            )
                        });
                        return Ok(());
                    }
                    let tbl = clean_name_cow(leaf.name).into_owned();
                    let ent = entities.entry(tbl).or_insert_with(|| EntityBuf {
                        fields: Vec::new(),
                        field_idx: HashMap::new(),
                        records: Vec::new(),
                        rec_idx: HashMap::new(),
                    });
                    let lt = match leaf.data_type {
                        DataType::Boolean => LakeColType::Boolean,
                        DataType::Number => LakeColType::Number,
                        DataType::String => {
                            if is_iso8601_timestamp(leaf.value) {
                                LakeColType::Timestamp
                            } else {
                                LakeColType::Text
                            }
                        }
                    };
                    let fidx = if let Some(&idx) = ent.field_idx.get(leaf.path) {
                        ent.fields[idx].2 += 1;
                        if ent.fields[idx].1 != lt {
                            ent.fields[idx].1 = LakeColType::Text;
                        }
                        idx
                    } else {
                        let idx = ent.fields.len();
                        ent.fields.push((leaf.path.to_owned(), lt, 1));
                        ent.field_idx.insert(leaf.path.to_owned(), idx);
                        idx
                    };
                    let ridx = if let Some(&idx) = ent.rec_idx.get(leaf.key) {
                        idx
                    } else {
                        let (r, pk, rk) = rec_meta.get(leaf.key).cloned().unwrap_or_else(|| {
                            (
                                rid,
                                leaf.parent_key.map(str::to_owned),
                                leaf.root_key.to_owned(),
                            )
                        });
                        let idx = ent.records.len();
                        ent.records.push(RecRow {
                            rid: r,
                            record_key: leaf.key.to_owned(),
                            parent_key: pk,
                            root_key: rk,
                            vals: Vec::new(),
                        });
                        ent.rec_idx.insert(leaf.key.to_owned(), idx);
                        idx
                    };
                    ent.records[ridx].vals.push((fidx, leaf.value.to_owned()));
                    Ok(())
                };
                stream_fn(&mut on_leaf)?;
            }

            let mut search_cnt = 0u64;
            for (table_name, ent) in entities {
                if ent.records.is_empty() || ent.fields.is_empty() {
                    continue;
                }
                let rel_name =
                    unique_pg_ident(&sanitize_pg_ident(&table_name), &mut self.used_rel_names);
                // Promote top 200 densest fields; rare sparse overflow fields pack into `_overflow` JSON!
                let mut order: Vec<usize> = (0..ent.fields.len()).collect();
                order.sort_by(|&a, &b| {
                    ent.fields[b]
                        .2
                        .cmp(&ent.fields[a].2)
                        .then_with(|| ent.fields[a].0.cmp(&ent.fields[b].0))
                });
                let min_rows = ((ent.records.len() as f64) * 0.05).ceil() as u64;
                let mut promoted: Vec<usize> = order
                    .iter()
                    .copied()
                    .filter(|&i| ent.fields[i].2 >= min_rows.max(1))
                    .take(200)
                    .collect();
                if promoted.is_empty() {
                    promoted = order.iter().copied().take(200).collect();
                }
                let mut promoted_pos: HashMap<usize, usize> = HashMap::new();
                let mut used_cols: HashSet<String> = HashSet::from([
                    "rid".to_owned(),
                    "record_key".to_owned(),
                    "parent_key".to_owned(),
                    "root_key".to_owned(),
                    "_overflow".to_owned(),
                ]);
                let mut col_names = Vec::with_capacity(promoted.len() + 1);
                let mut col_types = Vec::with_capacity(promoted.len() + 1);
                let mut col_fids = Vec::with_capacity(promoted.len() + 1);
                let mut col_counts = vec![0u64; promoted.len() + 1];

                for (pos, &fidx) in promoted.iter().enumerate() {
                    promoted_pos.insert(fidx, pos);
                    let cname =
                        unique_pg_ident(&sanitize_pg_ident(&ent.fields[fidx].0), &mut used_cols);
                    col_names.push(cname);
                    col_types.push(ent.fields[fidx].1);
                    col_fids.push(self.next_field_id);
                    self.next_field_id += 1;
                }
                let has_overflow = promoted.len() < ent.fields.len();
                if has_overflow {
                    col_names.push("_overflow".to_owned());
                    col_types.push(LakeColType::Text);
                    col_fids.push(self.next_field_id);
                    self.next_field_id += 1;
                } else {
                    col_counts.pop();
                }

                let pq_file_name = format!("{rel_name}.parquet");
                let pq_path = self.out_dir.join(&pq_file_name);
                let schema = build_arrow_schema(&col_names, &col_types);
                let mut pq_w = ArrowWriter::try_new(
                    File::create(&pq_path)?,
                    schema.clone(),
                    Some(Self::writer_props()),
                )
                .map_err(io::Error::other)?;
                let mut batch = TypedBatchBuilder::new(schema, &col_types);

                let n_cols = col_names.len();
                let mut row_slots: Vec<String> = vec![String::new(); n_cols];
                let mut overflow_map = serde_json::Map::new();

                for rec in &ent.records {
                    for s in &mut row_slots {
                        s.clear();
                    }
                    overflow_map.clear();
                    for (fidx, val) in &rec.vals {
                        if let Some(&pos) = promoted_pos.get(fidx) {
                            row_slots[pos].clone_from(val);
                            if should_index_search(col_types[pos], val) {
                                let nh = crate::norm_value_hash(val);
                                writeln!(
                                    self.search_writer,
                                    "{dataset_id}\t{nh}\t{}\t{}",
                                    col_fids[pos], rec.rid
                                )?;
                                search_cnt += 1;
                            }
                        } else if has_overflow {
                            overflow_map.insert(
                                ent.fields[*fidx].0.clone(),
                                serde_json::Value::String(val.clone()),
                            );
                        }
                    }
                    if has_overflow && !overflow_map.is_empty() {
                        row_slots[n_cols - 1] =
                            serde_json::to_string(&overflow_map).unwrap_or_default();
                    }
                    let refs: Vec<&str> = row_slots.iter().map(String::as_str).collect();
                    batch.push_row(
                        rec.rid,
                        &rec.record_key,
                        rec.parent_key.as_deref(),
                        &rec.root_key,
                        &refs,
                        &col_types,
                        None,
                        &mut col_counts,
                    );
                    if batch.len >= BATCH_ROWS {
                        let rb = batch.finish_batch()?;
                        pq_w.write(&rb).map_err(io::Error::other)?;
                    }
                }
                if batch.len > 0 {
                    let rb = batch.finish_batch()?;
                    pq_w.write(&rb).map_err(io::Error::other)?;
                }
                pq_w.close().map_err(io::Error::other)?;

                let catalog_cols = col_names
                    .into_iter()
                    .enumerate()
                    .map(|(i, name)| CatalogColumn {
                        field_id: col_fids[i],
                        name,
                        col_type: col_types[i].pg_type(),
                        non_null_rows: col_counts[i],
                    })
                    .collect();
                self.entities.push(CatalogEntity {
                    dataset_id,
                    source_name: source_name.to_owned(),
                    entity_name: rel_name,
                    parquet_file: pq_file_name,
                    row_count: ent.records.len() as u64,
                    columns: catalog_cols,
                });
            }

            *self.search_rows_by_ds.entry(dataset_id).or_insert(0) += search_cnt;
            Ok(())
        }

        /// Finalizes catalog JSON, PG 19 Hot Delta + Slim Search SQL, and DuckDB 2.0 HTAP views.
        pub fn finish(mut self) -> io::Result<()> {
            self.search_writer.flush()?;
            drop(self.search_writer);

            // 1. Write `folio_catalog.json`
            let cat_json = serde_json::to_vec_pretty(&self.entities)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            fs::write(self.out_dir.join("folio_catalog.json"), cat_json)?;

            // 2. Write `pg_hot_tier.sql` (PG 19 Hot Delta Tables + Slim `folio_search` + Catalog!)
            let mut pg = BufWriter::new(File::create(self.out_dir.join("pg_hot_tier.sql"))?);
            pg.write_all(super::DIRECT_LAKE_SCHEMA.as_bytes())?;
            pg.write_all(NORM_FUNCTIONS.as_bytes())?;
            pg.write_all(AUTO_INDEX_FN_SQL.as_bytes())?;

            writeln!(
                pg,
                "COPY folio_datasets (dataset_id, source_name) FROM stdin;"
            )?;
            for (d, src) in &self.datasets {
                writeln!(pg, "{d}\t{src}")?;
            }
            pg.write_all(b"\\.\n\n")?;

            for (d, _) in &self.datasets {
                writeln!(
                    pg,
                    "CREATE TABLE folio_search_d{d} PARTITION OF folio_search FOR VALUES IN ({d});"
                )?;
            }
            writeln!(pg)?;

            writeln!(
                pg,
                "COPY folio_fields (field_id, dataset_id, table_name, field_path, path_hash, data_type, row_count, record_count) FROM stdin;"
            )?;
            for ent in &self.entities {
                for c in &ent.columns {
                    let dt_code = match c.col_type {
                        "NUMERIC" => 1,
                        "BOOLEAN" => 2,
                        "TIMESTAMPTZ" => 3,
                        _ => 0,
                    };
                    let ph = crate::h64(format!("{}:{}", ent.entity_name, c.name).as_bytes());
                    writeln!(
                        pg,
                        "{}\t{}\t{}\t{}\t{ph}\t{dt_code}\t{}\t{}",
                        c.field_id,
                        ent.dataset_id,
                        ent.entity_name,
                        c.name,
                        c.non_null_rows,
                        ent.row_count
                    )?;
                }
            }
            pg.write_all(b"\\.\n\n")?;

            // Create empty hot delta tables in PG 19 matching every Parquet entity schema!
            for ent in &self.entities {
                let delta_name = format!("delta_{}", ent.entity_name);
                let q_delta = quote_ident(&delta_name);
                writeln!(pg, "CREATE TABLE lake.{q_delta} (")?;
                writeln!(pg, "    rid BIGINT NOT NULL,")?;
                writeln!(pg, "    record_key TEXT PRIMARY KEY,")?;
                writeln!(pg, "    parent_key TEXT,")?;
                write!(pg, "    root_key TEXT NOT NULL")?;
                for c in &ent.columns {
                    writeln!(pg, ",")?;
                    let pg_t = match c.col_type {
                        "NUMERIC" => "DOUBLE PRECISION",
                        other => other,
                    };
                    write!(pg, "    {} {pg_t}", quote_ident(&c.name))?;
                }
                writeln!(pg, "\n);")?;
                writeln!(
                    pg,
                    "CREATE INDEX {} ON lake.{q_delta} (rid);",
                    quote_ident(&format!("{delta_name}_rid_idx"))
                )?;
                writeln!(
                    pg,
                    "INSERT INTO folio_entities (dataset_id, table_name, view_name, materialized, record_count, typed_columns, overflow_fields) VALUES ({}, {}, {}, true, {}, {}, 0);",
                    ent.dataset_id,
                    sql_lit(&ent.entity_name),
                    sql_lit(&format!("lake.{}", ent.entity_name)),
                    ent.row_count,
                    ent.columns.len()
                )?;
            }
            writeln!(pg)?;

            // Load slim `folio_search` via COPY
            let total_search: u64 = self.search_rows_by_ds.values().sum();
            if total_search > 0 {
                writeln!(
                    pg,
                    "COPY folio_search (dataset_id, norm_hash, field_id, rid) FROM stdin;"
                )?;
                super::stream_file_into(&self.search_spool_path, &mut pg)?;
                pg.write_all(b"\\.\n")?;
                for (d, _) in &self.datasets {
                    if self.search_rows_by_ds.get(d).copied().unwrap_or(0) > 0 {
                        writeln!(
                            pg,
                            "CREATE INDEX folio_search_d{d}_nh_idx ON folio_search_d{d} (norm_hash) INCLUDE (field_id, rid);"
                        )?;
                        writeln!(
                            pg,
                            "CREATE INDEX folio_search_d{d}_fid_idx ON folio_search_d{d} (field_id, norm_hash);"
                        )?;
                    }
                }
            }
            pg.write_all(super::DIRECT_LAKE_HELPERS.as_bytes())?;
            writeln!(
                pg,
                "ANALYZE folio_datasets, folio_fields, folio_entities, folio_search;"
            )?;
            pg.flush()?;
            let _ = fs::remove_file(&self.search_spool_path);

            // 3. Write `duckdb_htap.sql` (zero-copy Parquet + live PG 19 hot deltas)
            //    and `duckdb_htap_cached.sql` (warm DuckDB columnar cache + live PG 19 hot deltas).
            let mut dk = BufWriter::new(File::create(self.out_dir.join("duckdb_htap.sql"))?);
            let mut dkc =
                BufWriter::new(File::create(self.out_dir.join("duckdb_htap_cached.sql"))?);
            let abs_dir = fs::canonicalize(&self.out_dir).unwrap_or_else(|_| self.out_dir.clone());
            for w in [&mut dk, &mut dkc] {
                writeln!(w, "INSTALL postgres;")?;
                writeln!(w, "LOAD postgres;")?;
                writeln!(w, "CREATE SCHEMA IF NOT EXISTS lake;")?;
                writeln!(
                    w,
                    "-- Attach your live PostgreSQL 19 hot-delta database before sourcing, e.g.:\n-- ATTACH 'dbname=folio_bench' AS pg (TYPE POSTGRES);\n"
                )?;
            }
            for ent in &self.entities {
                let pq_abs = abs_dir.join(&ent.parquet_file);
                let pq_lit = sql_lit(&pq_abs.display().to_string());
                let q_view = quote_ident(&ent.entity_name);
                let q_cold = quote_ident(&format!("_cold_{}", ent.entity_name));
                let q_delta = quote_ident(&format!("delta_{}", ent.entity_name));
                writeln!(
                    dk,
                    "CREATE OR REPLACE VIEW lake.{q_view} AS\nSELECT p.* FROM read_parquet({pq_lit}) p\nWHERE NOT EXISTS (SELECT 1 FROM pg.lake.{q_delta} d WHERE d.rid = p.rid)\nUNION ALL BY NAME\nSELECT * FROM pg.lake.{q_delta};\n"
                )?;
                writeln!(
                    dkc,
                    "CREATE OR REPLACE TABLE lake.{q_cold} AS SELECT * FROM read_parquet({pq_lit});\nCREATE OR REPLACE VIEW lake.{q_view} AS\nSELECT p.* FROM lake.{q_cold} p\nWHERE NOT EXISTS (SELECT 1 FROM pg.lake.{q_delta} d WHERE d.rid = p.rid)\nUNION ALL BY NAME\nSELECT * FROM pg.lake.{q_delta};\n"
                )?;
            }
            dk.flush()?;
            dkc.flush()?;
            Ok(())
        }
    }

    fn build_arrow_schema(names: &[String], types: &[LakeColType]) -> Arc<Schema> {
        let mut fields = vec![
            Field::new("rid", ArrowType::Int64, false),
            Field::new("record_key", ArrowType::Utf8, false),
            Field::new("parent_key", ArrowType::Utf8, true),
            Field::new("root_key", ArrowType::Utf8, false),
        ];
        for (name, &ct) in names.iter().zip(types.iter()) {
            let at = match ct {
                LakeColType::Text | LakeColType::Timestamp => ArrowType::Utf8,
                LakeColType::Number => ArrowType::Float64,
                LakeColType::Boolean => ArrowType::Boolean,
            };
            fields.push(Field::new(name, at, true));
        }
        Arc::new(Schema::new(fields))
    }

    enum ColBuilder {
        Str(StringBuilder),
        Num(Float64Builder),
        Bool(BooleanBuilder),
    }

    struct TypedBatchBuilder {
        schema: Arc<Schema>,
        rid: Int64Builder,
        rk: StringBuilder,
        pk: StringBuilder,
        root: StringBuilder,
        cols: Vec<ColBuilder>,
        len: usize,
    }

    impl TypedBatchBuilder {
        fn new(schema: Arc<Schema>, types: &[LakeColType]) -> Self {
            let cols = types
                .iter()
                .map(|&ct| match ct {
                    LakeColType::Text | LakeColType::Timestamp => {
                        ColBuilder::Str(StringBuilder::with_capacity(BATCH_ROWS, BATCH_ROWS * 16))
                    }
                    LakeColType::Number => {
                        ColBuilder::Num(Float64Builder::with_capacity(BATCH_ROWS))
                    }
                    LakeColType::Boolean => {
                        ColBuilder::Bool(BooleanBuilder::with_capacity(BATCH_ROWS))
                    }
                })
                .collect();
            Self {
                schema,
                rid: Int64Builder::with_capacity(BATCH_ROWS),
                rk: StringBuilder::with_capacity(BATCH_ROWS, BATCH_ROWS * 32),
                pk: StringBuilder::with_capacity(BATCH_ROWS, BATCH_ROWS * 32),
                root: StringBuilder::with_capacity(BATCH_ROWS, BATCH_ROWS * 32),
                cols,
                len: 0,
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn push_row(
            &mut self,
            rid: i64,
            rk: &str,
            pk: Option<&str>,
            root: &str,
            cells: &[&str],
            types: &[LakeColType],
            null_sentinel: Option<&str>,
            counts: &mut [u64],
        ) {
            self.rid.append_value(rid);
            self.rk.append_value(rk);
            match pk {
                Some(p) => self.pk.append_value(p),
                None => self.pk.append_null(),
            }
            self.root.append_value(root);

            for (ci, builder) in self.cols.iter_mut().enumerate() {
                let raw = cells.get(ci).copied().unwrap_or("");
                if raw.is_empty() || null_sentinel.is_some_and(|n| raw == n) {
                    match builder {
                        ColBuilder::Str(b) => b.append_null(),
                        ColBuilder::Num(b) => b.append_null(),
                        ColBuilder::Bool(b) => b.append_null(),
                    }
                    continue;
                }
                match (builder, types[ci]) {
                    (ColBuilder::Str(b), _) => {
                        b.append_value(raw);
                        counts[ci] += 1;
                    }
                    (ColBuilder::Num(b), _) => {
                        if let Ok(v) = raw.parse::<f64>() {
                            b.append_value(v);
                            counts[ci] += 1;
                        } else {
                            b.append_null();
                        }
                    }
                    (ColBuilder::Bool(b), _) => {
                        if raw.eq_ignore_ascii_case("true") {
                            b.append_value(true);
                            counts[ci] += 1;
                        } else if raw.eq_ignore_ascii_case("false") {
                            b.append_value(false);
                            counts[ci] += 1;
                        } else {
                            b.append_null();
                        }
                    }
                }
            }
            self.len += 1;
        }

        fn finish_batch(&mut self) -> io::Result<RecordBatch> {
            let mut arrays: Vec<ArrayRef> = Vec::with_capacity(4 + self.cols.len());
            arrays.push(Arc::new(self.rid.finish()));
            arrays.push(Arc::new(self.rk.finish()));
            arrays.push(Arc::new(self.pk.finish()));
            arrays.push(Arc::new(self.root.finish()));
            for c in &mut self.cols {
                match c {
                    ColBuilder::Str(b) => arrays.push(Arc::new(b.finish())),
                    ColBuilder::Num(b) => arrays.push(Arc::new(b.finish())),
                    ColBuilder::Bool(b) => arrays.push(Arc::new(b.finish())),
                }
            }
            self.len = 0;
            RecordBatch::try_new(self.schema.clone(), arrays).map_err(io::Error::other)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_lake_writer_skips_leaves_for_csv_and_emits_slim_search() {
        let mut writer = DirectLakeWriter::new().unwrap();
        let csv = b"code,title,score\nLHR,Heathrow,99\nJFK,1917,85\n";
        let n = writer
            .ingest_delimited("airports", &csv[..], b',', None)
            .unwrap();
        assert_eq!(n, 2);
        let sql = String::from_utf8(writer.finish_into(Vec::new()).unwrap()).unwrap();
        assert!(sql.contains("CREATE TABLE lake.\"mat_airports\""));
        assert!(sql.contains("CREATE TABLE folio_search_d1 PARTITION OF folio_search"));
        assert!(sql.contains("folio_search_global"));
        assert!(!sql.contains("CREATE TABLE leaves_text"));
    }

    #[test]
    fn delta_upsert_generates_on_conflict_sql() {
        let csv = b"tconst,primary_title\ntt9999,Delta Film\n";
        let mut out = Vec::new();
        let n =
            DirectLakeWriter::write_delimited_delta("titles", &csv[..], b',', None, 100, &mut out)
                .unwrap();
        assert_eq!(n, 1);
        let sql = String::from_utf8(out).unwrap();
        assert!(sql.contains("ON CONFLICT (record_key) DO UPDATE SET"));
        assert!(sql.contains("Delta Film"));
    }

    #[cfg(feature = "parquet")]
    #[test]
    fn parquet_lake_writer_emits_zstd_parquet_and_htap_scripts() {
        let tmp = std::env::temp_dir().join(format!("folio_pq_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let mut writer = parquet_out::ParquetLakeWriter::new(&tmp).unwrap();
        let csv = b"code,elev\nLHR,83\nJFK,13\n";
        assert_eq!(
            writer
                .ingest_delimited("airports", &csv[..], b',', None)
                .unwrap(),
            2
        );
        writer.finish().unwrap();
        assert!(tmp.join("airports.parquet").exists());
        assert!(tmp.join("folio_catalog.json").exists());
        assert!(tmp.join("pg_hot_tier.sql").exists());
        assert!(tmp.join("duckdb_htap.sql").exists());
        let _ = fs::remove_dir_all(&tmp);
    }
}
