use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{DataType, Leaf, LeafRef};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SqlLayout {
    /// Original single-table `nodes` schema and 4 B-tree indexes.
    #[default]
    Nodes,
    /// Same `nodes` table with covering indexes, partial `_tree` indexes, and extended stats.
    NodesOpt,
}

/// Configuration for the dictionary-coded, dataset-partitioned Folio Data Lake writer.
#[derive(Clone, Copy, Debug)]
pub struct LakeConfig {
    /// When `Some(threshold)`, entities with `record_count >= threshold` are automatically
    /// materialized into typed PostgreSQL tables (`lake.mat_<entity>`) with data-driven indexes,
    /// while smaller/sparse entities are exposed as uniform `lake.<entity>` views over `leaves_*`.
    /// When `None`, only the partitioned `leaves_*` tables and catalog are emitted.
    pub materialize_threshold: Option<u64>,
    /// Minimum fraction of records in an entity that must populate a field for it to be included
    /// as a typed column in a materialized table (sparse fields stay in `leaves_*` as overflow).
    pub dense_fill_ratio: f64,
    /// Maximum number of typed columns promoted per materialized table.
    pub max_materialized_columns: usize,
}

impl Default for LakeConfig {
    fn default() -> Self {
        Self {
            materialize_threshold: None,
            dense_fill_ratio: 0.05,
            max_materialized_columns: 200,
        }
    }
}

impl LakeConfig {
    #[must_use]
    pub fn hybrid(threshold: u64) -> Self {
        Self {
            materialize_threshold: Some(threshold),
            ..Self::default()
        }
    }
}

const SCHEMA: &str = "DROP TABLE IF EXISTS nodes CASCADE;\n\
\n\
CREATE TABLE nodes (\n\
    id TEXT NOT NULL,\n\
    parent_id TEXT,\n\
    name TEXT NOT NULL,\n\
    path TEXT NOT NULL,\n\
    data_type TEXT NOT NULL,\n\
    value TEXT,\n\
    key UUID NOT NULL,\n\
    parent_key UUID,\n\
    path_hash BIGINT NOT NULL,\n\
    value_hash BIGINT NOT NULL\n\
);\n\
\n\
CREATE OR REPLACE FUNCTION folio_h64(TEXT) RETURNS BIGINT\n\
LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE\n\
AS $$ SELECT ('x' || encode(substr(sha256(convert_to($1, 'UTF8')), 1, 8), 'hex'))::bit(64)::bigint $$;\n\n";

pub(crate) const NORM_FUNCTIONS: &str = "\
CREATE OR REPLACE FUNCTION folio_norm_text(TEXT) RETURNS TEXT\n\
LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE\n\
AS $$\n\
  SELECT CASE\n\
    WHEN btrim($1) ~ '^[+-]?[0-9]+(\\.[0-9]+)?$' THEN\n\
      CASE\n\
        WHEN regexp_replace(regexp_replace(regexp_replace(ltrim(btrim($1), '+'), '^(-?)0+([0-9])', '\\1\\2'), '(\\.[0-9]*[1-9])0+$', '\\1'), '\\.0+$', '') = '-0' THEN '0'\n\
        ELSE regexp_replace(regexp_replace(regexp_replace(ltrim(btrim($1), '+'), '^(-?)0+([0-9])', '\\1\\2'), '(\\.[0-9]*[1-9])0+$', '\\1'), '\\.0+$', '')\n\
      END\n\
    ELSE lower(btrim($1))\n\
  END\n\
$$;\n\
\n\
CREATE OR REPLACE FUNCTION folio_norm_h64(TEXT) RETURNS BIGINT\n\
LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE\n\
AS $$ SELECT folio_h64(folio_norm_text($1)) $$;\n\n";

const COLUMNS: &str =
    "id, parent_id, name, path, data_type, value, key, parent_key, path_hash, value_hash";

const INDEXES_NODES: &str = "\n\
CREATE INDEX nodes_name_key_idx ON nodes (name, key);\n\
CREATE INDEX nodes_parent_key_idx ON nodes (parent_key);\n\
CREATE INDEX nodes_name_path_idx ON nodes (name, path);\n\
CREATE INDEX nodes_path_value_hash_idx ON nodes (path_hash, value_hash);\n";

const INDEXES_NODES_OPT: &str = "\n\
CREATE INDEX nodes_name_key_idx ON nodes (name, key);\n\
CREATE INDEX nodes_name_path_key_idx ON nodes (name, path, key);\n\
CREATE INDEX nodes_path_value_hash_idx ON nodes (path_hash, value_hash) INCLUDE (key);\n\
CREATE INDEX nodes_tree_parent_idx ON nodes (parent_key) INCLUDE (key, value) WHERE name = '_tree';\n\
CREATE INDEX nodes_tree_val_idx ON nodes (value, key) WHERE name = '_tree';\n\
CREATE STATISTICS nodes_npv_stats (ndistinct, dependencies, mcv) ON name, path, value FROM nodes;\n\
ANALYZE nodes;\n";

pub struct SqlWriter<W: Write> {
    writer: W,
    layout: SqlLayout,
    started: bool,
}

pub struct InsertSqlWriter<W: Write> {
    writer: W,
    layout: SqlLayout,
}

impl<W: Write> InsertSqlWriter<W> {
    pub fn new(writer: W) -> io::Result<Self> {
        Self::with_layout(writer, SqlLayout::Nodes)
    }

    pub fn with_layout(mut writer: W, layout: SqlLayout) -> io::Result<Self> {
        writer.write_all(SCHEMA.as_bytes())?;
        if layout == SqlLayout::NodesOpt {
            writer.write_all(NORM_FUNCTIONS.as_bytes())?;
        }
        Ok(Self { writer, layout })
    }

    pub fn write_leaf_ref(&mut self, leaf: LeafRef<'_>) -> io::Result<()> {
        if leaf.key.is_empty() {
            return Err(missing_keys_error());
        }
        let clean = clean_name_cow(leaf.name);
        write!(self.writer, "INSERT INTO nodes ({COLUMNS}) VALUES (")?;
        write_sql_literal(&mut self.writer, leaf.id)?;
        self.writer.write_all(b", ")?;
        match leaf.parent_id {
            Some(parent) => write_sql_literal(&mut self.writer, parent)?,
            None => self.writer.write_all(b"NULL")?,
        }
        self.writer.write_all(b", ")?;
        write_sql_literal(&mut self.writer, &clean)?;
        self.writer.write_all(b", ")?;
        write_sql_literal(&mut self.writer, leaf.path)?;
        self.writer.write_all(b", '")?;
        self.writer
            .write_all(data_type_str(leaf.data_type).as_bytes())?;
        self.writer.write_all(b"', ")?;
        write_sql_literal(&mut self.writer, leaf.value)?;
        self.writer.write_all(b", '")?;
        self.writer.write_all(leaf.key.as_bytes())?;
        self.writer.write_all(b"', ")?;
        match leaf.parent_key {
            Some(parent_key) => {
                self.writer.write_all(b"'")?;
                self.writer.write_all(parent_key.as_bytes())?;
                self.writer.write_all(b"'")?;
            }
            None => self.writer.write_all(b"NULL")?,
        }
        writeln!(
            self.writer,
            ", {}, {});",
            leaf.path_hash,
            crate::value_hash(leaf.value),
        )
    }

    pub fn write_leaves(&mut self, leaves: &[Leaf]) -> io::Result<()> {
        require_keys(leaves)?;
        for leaf in leaves {
            let value = leaf.value_text_cow();
            self.write_leaf_ref(LeafRef {
                data_type: leaf.data_type,
                name: &leaf.name,
                id: &leaf.id,
                parent_id: leaf.parent_id.as_deref(),
                path: &leaf.path,
                value: &value,
                key: &leaf.key,
                parent_key: leaf.parent_key.as_deref(),
                root_key: &leaf.key,
                path_hash: leaf.path_hash,
            })?;
        }
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<W> {
        let indexes = match self.layout {
            SqlLayout::Nodes => INDEXES_NODES,
            SqlLayout::NodesOpt => INDEXES_NODES_OPT,
        };
        self.writer.write_all(indexes.as_bytes())?;
        self.writer.flush()?;
        Ok(self.writer)
    }
}

impl<W: Write> SqlWriter<W> {
    pub fn new(writer: W) -> io::Result<Self> {
        Self::with_layout(writer, SqlLayout::Nodes)
    }

    pub fn with_layout(mut writer: W, layout: SqlLayout) -> io::Result<Self> {
        writer.write_all(SCHEMA.as_bytes())?;
        if layout == SqlLayout::NodesOpt {
            writer.write_all(NORM_FUNCTIONS.as_bytes())?;
        }
        Ok(Self {
            writer,
            layout,
            started: false,
        })
    }

    #[inline]
    pub fn write_leaf_ref(&mut self, leaf: LeafRef<'_>) -> io::Result<()> {
        if leaf.key.is_empty() {
            return Err(missing_keys_error());
        }
        if !self.started {
            writeln!(self.writer, "COPY nodes ({COLUMNS}) FROM stdin;")?;
            self.started = true;
        }
        let clean = clean_name_cow(leaf.name);
        write_copy_escaped(&mut self.writer, leaf.id)?;
        self.writer.write_all(b"\t")?;
        match leaf.parent_id {
            Some(parent) => write_copy_escaped(&mut self.writer, parent)?,
            None => self.writer.write_all(b"\\N")?,
        }
        self.writer.write_all(b"\t")?;
        write_copy_escaped(&mut self.writer, &clean)?;
        self.writer.write_all(b"\t")?;
        write_copy_escaped(&mut self.writer, leaf.path)?;
        self.writer.write_all(b"\t")?;
        self.writer
            .write_all(data_type_str(leaf.data_type).as_bytes())?;
        self.writer.write_all(b"\t")?;
        write_copy_escaped(&mut self.writer, leaf.value)?;
        self.writer.write_all(b"\t")?;
        self.writer.write_all(leaf.key.as_bytes())?;
        self.writer.write_all(b"\t")?;
        match leaf.parent_key {
            Some(parent_key) => self.writer.write_all(parent_key.as_bytes())?,
            None => self.writer.write_all(b"\\N")?,
        }
        let val_hash = crate::value_hash(leaf.value);
        writeln!(self.writer, "\t{}\t{}", leaf.path_hash, val_hash)
    }

    pub fn write_leaves(&mut self, leaves: &[Leaf]) -> io::Result<()> {
        require_keys(leaves)?;
        for leaf in leaves {
            let value = leaf.value_text_cow();
            self.write_leaf_ref(LeafRef {
                data_type: leaf.data_type,
                name: &leaf.name,
                id: &leaf.id,
                parent_id: leaf.parent_id.as_deref(),
                path: &leaf.path,
                value: &value,
                key: &leaf.key,
                parent_key: leaf.parent_key.as_deref(),
                root_key: &leaf.key,
                path_hash: leaf.path_hash,
            })?;
        }
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<W> {
        if self.started {
            self.writer.write_all(b"\\.\n")?;
        }
        let indexes = match self.layout {
            SqlLayout::Nodes => INDEXES_NODES,
            SqlLayout::NodesOpt => INDEXES_NODES_OPT,
        };
        self.writer.write_all(indexes.as_bytes())?;
        self.writer.flush()?;
        Ok(self.writer)
    }
}

struct FieldMeta {
    field_id: i32,
    dataset_id: i16,
    table_name: String,
    field_path: String,
    path_hash: i64,
    data_type: u8, // 0=text, 1=num, 2=bool, 3=timestamptz
    row_count: u64,
}

struct DatasetMeta {
    dataset_id: i16,
    source_name: String,
    rec_rows: u64,
    text_rows: u64,
    num_rows: u64,
    bool_rows: u64,
    ts_rows: u64,
    has_nested_children: bool,
}

struct ActiveSpool {
    dataset_idx: usize,
    rec_writer: BufWriter<File>,
    text_writer: BufWriter<File>,
    num_writer: BufWriter<File>,
    bool_writer: BufWriter<File>,
    ts_writer: BufWriter<File>,
}

/// Streaming writer for the dictionary-coded, dataset-partitioned Folio Hybrid Data Lake:
/// - `folio_datasets`: dataset registry (`dataset_id`, `source_name`)
/// - `folio_fields`: schema catalog (`field_id`, `dataset_id`, `table_name`, `field_path`, `data_type`, `row_count`)
/// - `folio_records`: LIST-partitioned hierarchy table (`dataset_id`, `record_key`, `parent_key`, `root_key`, `table_name`)
/// - `leaves_text` / `leaves_num` / `leaves_bool` / `leaves_ts`: LIST-partitioned typed value tables
///   with denormalized `parent_key`, `norm_hash` for tolerant cross-format joins, and fixed-width covering indexes.
/// - In hybrid mode (`LakeConfig::hybrid(threshold)`), automatically promotes large entities into
///   typed `lake.mat_<entity>` tables with data-driven `pg_stats` indexes and exposes all entities
///   through uniform `lake.<entity>` views, plus `folio_discover_joins()` for automatic join discovery.
pub struct TypedLeavesWriter {
    config: LakeConfig,
    spool_dir: PathBuf,
    datasets: Vec<DatasetMeta>,
    dataset_by_name: HashMap<String, usize>,
    active: Option<ActiveSpool>,
    fields: Vec<FieldMeta>,
    field_ids: HashMap<(i16, i64, u8), usize>,
    /// Tracks `(dataset_id, table_name) -> (record_count, has_parent_links)` from `_tree` rows.
    table_stats: BTreeMap<(i16, String), (u64, bool)>,
    table_stats_cache: HashMap<(i16, i64), (String, u64, bool)>,
}

impl TypedLeavesWriter {
    pub fn new() -> io::Result<Self> {
        Self::with_config(LakeConfig::default())
    }

    pub fn with_config(config: LakeConfig) -> io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let spool_dir =
            std::env::temp_dir().join(format!("folio_lake_spool_{}_{}", std::process::id(), nanos));
        fs::create_dir_all(&spool_dir)?;
        Ok(Self {
            config,
            spool_dir,
            datasets: Vec::new(),
            dataset_by_name: HashMap::new(),
            active: None,
            fields: Vec::new(),
            field_ids: HashMap::new(),
            table_stats: BTreeMap::new(),
            table_stats_cache: HashMap::new(),
        })
    }

    /// Switches the active dataset partition. Each dataset gets its own `dataset_id` and
    /// dedicated PostgreSQL LIST partitions (`leaves_*_d<id>`, `folio_records_d<id>`).
    pub fn begin_dataset(&mut self, source_name: &str) -> io::Result<i16> {
        if let Some(&idx) = self.dataset_by_name.get(source_name) {
            if self.active.as_ref().is_some_and(|a| a.dataset_idx == idx) {
                return Ok(self.datasets[idx].dataset_id);
            }
            self.flush_active()?;
            let id = self.datasets[idx].dataset_id;
            self.active = Some(self.open_spool(idx, id, true)?);
            return Ok(id);
        }
        self.flush_active()?;
        let idx = self.datasets.len();
        let dataset_id = i16::try_from(idx + 1).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "too many datasets (>32767)")
        })?;
        self.datasets.push(DatasetMeta {
            dataset_id,
            source_name: source_name.to_owned(),
            rec_rows: 0,
            text_rows: 0,
            num_rows: 0,
            bool_rows: 0,
            ts_rows: 0,
            has_nested_children: false,
        });
        self.dataset_by_name.insert(source_name.to_owned(), idx);
        self.active = Some(self.open_spool(idx, dataset_id, false)?);
        Ok(dataset_id)
    }

    fn flush_active(&mut self) -> io::Result<()> {
        if let Some(mut active) = self.active.take() {
            active.rec_writer.flush()?;
            active.text_writer.flush()?;
            active.num_writer.flush()?;
            active.bool_writer.flush()?;
            active.ts_writer.flush()?;
        }
        Ok(())
    }

    fn open_spool(
        &self,
        dataset_idx: usize,
        dataset_id: i16,
        append: bool,
    ) -> io::Result<ActiveSpool> {
        let open = |suffix: &str| -> io::Result<File> {
            fs::OpenOptions::new()
                .create(true)
                .write(true)
                .append(append)
                .truncate(!append)
                .open(self.spool_path(dataset_id, suffix))
        };
        Ok(ActiveSpool {
            dataset_idx,
            rec_writer: BufWriter::with_capacity(128 * 1024, open("records")?),
            text_writer: BufWriter::with_capacity(256 * 1024, open("text")?),
            num_writer: BufWriter::with_capacity(128 * 1024, open("num")?),
            bool_writer: BufWriter::with_capacity(32 * 1024, open("bool")?),
            ts_writer: BufWriter::with_capacity(64 * 1024, open("ts")?),
        })
    }

    fn spool_path(&self, dataset_id: i16, kind: &str) -> PathBuf {
        self.spool_dir.join(format!("d{dataset_id}_{kind}.tsv"))
    }

    pub fn write_leaf_ref(&mut self, leaf: LeafRef<'_>) -> io::Result<()> {
        if leaf.key.is_empty() {
            return Err(missing_keys_error());
        }
        if self.active.is_none() {
            self.begin_dataset("default")?;
        }
        let active_idx = self
            .active
            .as_ref()
            .expect("active spool initialized")
            .dataset_idx;
        let dataset_id = self.datasets[active_idx].dataset_id;

        if leaf.name == "_tree" {
            let is_deep_child = leaf.parent_key.is_some_and(|pk| pk != leaf.root_key);
            if is_deep_child {
                self.datasets[active_idx].has_nested_children = true;
            }
            if let Some(entry) = self
                .table_stats_cache
                .get_mut(&(dataset_id, leaf.path_hash))
            {
                entry.1 += 1;
                if is_deep_child {
                    entry.2 = true;
                }
            } else {
                let clean_tbl = clean_name_cow(leaf.value).into_owned();
                self.table_stats_cache
                    .insert((dataset_id, leaf.path_hash), (clean_tbl, 1, is_deep_child));
            }

            let active = self.active.as_mut().expect("active spool");
            write!(active.rec_writer, "{dataset_id}\t{}\t", leaf.key)?;
            match leaf.parent_key {
                Some(pk) => active.rec_writer.write_all(pk.as_bytes())?,
                None => active.rec_writer.write_all(b"\\N")?,
            }
            write!(active.rec_writer, "\t{}\t", leaf.root_key)?;
            write_copy_escaped(&mut active.rec_writer, leaf.value)?;
            active.rec_writer.write_all(b"\n")?;
            self.datasets[active_idx].rec_rows += 1;
            return Ok(());
        }

        let clean = clean_name_cow(leaf.name);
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
        let field_id = self.intern_field(dataset_id, &clean, leaf.path, leaf.path_hash, type_code);
        let active = self.active.as_mut().expect("active spool");

        match type_code {
            0 => {
                let vh = crate::value_hash(leaf.value);
                let nh = crate::norm_value_hash(leaf.value);
                write!(
                    active.text_writer,
                    "{dataset_id}\t{field_id}\t{}\t",
                    leaf.key
                )?;
                write_opt_key(&mut active.text_writer, leaf.parent_key)?;
                active.text_writer.write_all(b"\t")?;
                write_copy_escaped(&mut active.text_writer, leaf.value)?;
                writeln!(active.text_writer, "\t{vh}\t{nh}")?;
                self.datasets[active_idx].text_rows += 1;
            }
            1 => {
                let nh = crate::norm_value_hash(leaf.value);
                write!(
                    active.num_writer,
                    "{dataset_id}\t{field_id}\t{}\t",
                    leaf.key
                )?;
                write_opt_key(&mut active.num_writer, leaf.parent_key)?;
                active.num_writer.write_all(b"\t")?;
                write_copy_escaped(&mut active.num_writer, leaf.value)?;
                active.num_writer.write_all(b"\t")?;
                write_copy_escaped(&mut active.num_writer, leaf.value)?;
                writeln!(active.num_writer, "\t{nh}")?;
                self.datasets[active_idx].num_rows += 1;
            }
            2 => {
                let b = if leaf.value.eq_ignore_ascii_case("true") {
                    "t"
                } else {
                    "f"
                };
                write!(
                    active.bool_writer,
                    "{dataset_id}\t{field_id}\t{}\t",
                    leaf.key
                )?;
                write_opt_key(&mut active.bool_writer, leaf.parent_key)?;
                writeln!(active.bool_writer, "\t{b}")?;
                self.datasets[active_idx].bool_rows += 1;
            }
            3 => {
                write!(active.ts_writer, "{dataset_id}\t{field_id}\t{}\t", leaf.key)?;
                write_opt_key(&mut active.ts_writer, leaf.parent_key)?;
                active.ts_writer.write_all(b"\t")?;
                write_copy_escaped(&mut active.ts_writer, leaf.value)?;
                active.ts_writer.write_all(b"\t")?;
                write_copy_escaped(&mut active.ts_writer, leaf.value)?;
                active.ts_writer.write_all(b"\n")?;
                self.datasets[active_idx].ts_rows += 1;
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    fn intern_field(
        &mut self,
        dataset_id: i16,
        table: &str,
        path: &str,
        path_hash: i64,
        type_code: u8,
    ) -> i32 {
        let key = (dataset_id, path_hash, type_code);
        if let Some(&idx) = self.field_ids.get(&key) {
            self.fields[idx].row_count += 1;
            return self.fields[idx].field_id;
        }
        let idx = self.fields.len();
        let field_id = i32::try_from(idx + 1).unwrap_or(i32::MAX);
        self.fields.push(FieldMeta {
            field_id,
            dataset_id,
            table_name: table.to_owned(),
            field_path: path.to_owned(),
            path_hash,
            data_type: type_code,
            row_count: 1,
        });
        self.field_ids.insert(key, idx);
        field_id
    }

    pub fn finish_into<W: Write>(mut self, mut out: W) -> io::Result<W> {
        self.flush_active()?;
        for ((dataset_id, _), (tbl, cnt, has_par)) in std::mem::take(&mut self.table_stats_cache) {
            let entry = self
                .table_stats
                .entry((dataset_id, tbl))
                .or_insert((0, false));
            entry.0 += cnt;
            entry.1 |= has_par;
        }

        out.write_all(TYPED_SCHEMA.as_bytes())?;
        out.write_all(NORM_FUNCTIONS.as_bytes())?;

        // 1. Populate dataset registry and create per-dataset LIST partitions.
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
                "CREATE TABLE folio_records_d{d} PARTITION OF folio_records FOR VALUES IN ({d});"
            )?;
            writeln!(
                out,
                "CREATE TABLE leaves_text_d{d} PARTITION OF leaves_text FOR VALUES IN ({d});"
            )?;
            writeln!(
                out,
                "CREATE TABLE leaves_num_d{d} PARTITION OF leaves_num FOR VALUES IN ({d});"
            )?;
            writeln!(
                out,
                "CREATE TABLE leaves_bool_d{d} PARTITION OF leaves_bool FOR VALUES IN ({d});"
            )?;
            writeln!(
                out,
                "CREATE TABLE leaves_ts_d{d} PARTITION OF leaves_ts FOR VALUES IN ({d});"
            )?;
        }
        out.write_all(b"\n")?;

        // 2. Populate folio_fields catalog with exact row_count & table record_count.
        writeln!(
            out,
            "COPY folio_fields (field_id, dataset_id, table_name, field_path, path_hash, data_type, row_count, record_count) FROM stdin;"
        )?;
        for f in &self.fields {
            let rec_cnt = self
                .table_stats
                .get(&(f.dataset_id, f.table_name.clone()))
                .map_or(f.row_count, |(c, _)| *c);
            write!(out, "{}\t{}\t", f.field_id, f.dataset_id)?;
            write_copy_escaped(&mut out, &f.table_name)?;
            out.write_all(b"\t")?;
            write_copy_escaped(&mut out, &f.field_path)?;
            writeln!(
                out,
                "\t{}\t{}\t{}\t{}",
                f.path_hash, f.data_type, f.row_count, rec_cnt
            )?;
        }
        out.write_all(b"\\.\n\n")?;

        // 3. Stream each dataset directly into its own child partitions (zero routing overhead!).
        for ds in &self.datasets {
            let d = ds.dataset_id;
            if ds.rec_rows > 0 {
                writeln!(
                    out,
                    "COPY folio_records_d{d} (dataset_id, record_key, parent_key, root_key, table_name) FROM stdin;"
                )?;
                stream_file_into(&self.spool_path(d, "records"), &mut out)?;
                out.write_all(b"\\.\n")?;
            }
            if ds.text_rows > 0 {
                writeln!(
                    out,
                    "COPY leaves_text_d{d} (dataset_id, field_id, record_key, parent_key, val, val_hash, norm_hash) FROM stdin;"
                )?;
                stream_file_into(&self.spool_path(d, "text"), &mut out)?;
                out.write_all(b"\\.\n")?;
            }
            if ds.num_rows > 0 {
                writeln!(
                    out,
                    "COPY leaves_num_d{d} (dataset_id, field_id, record_key, parent_key, val, raw_text, norm_hash) FROM stdin;"
                )?;
                stream_file_into(&self.spool_path(d, "num"), &mut out)?;
                out.write_all(b"\\.\n")?;
            }
            if ds.bool_rows > 0 {
                writeln!(
                    out,
                    "COPY leaves_bool_d{d} (dataset_id, field_id, record_key, parent_key, val) FROM stdin;"
                )?;
                stream_file_into(&self.spool_path(d, "bool"), &mut out)?;
                out.write_all(b"\\.\n")?;
            }
            if ds.ts_rows > 0 {
                writeln!(
                    out,
                    "COPY leaves_ts_d{d} (dataset_id, field_id, record_key, parent_key, val, raw_text) FROM stdin;"
                )?;
                stream_file_into(&self.spool_path(d, "ts"), &mut out)?;
                out.write_all(b"\\.\n")?;
            }
            out.write_all(b"\n")?;
        }

        // 4. Create local covering indexes + extended statistics per non-empty partition.
        writeln!(
            out,
            "CREATE INDEX folio_fields_tbl_path_idx ON folio_fields (table_name, field_path, data_type);"
        )?;
        for ds in &self.datasets {
            let d = ds.dataset_id;
            if ds.rec_rows > 0 {
                writeln!(
                    out,
                    "CREATE INDEX folio_records_d{d}_key_idx ON folio_records_d{d} (record_key) INCLUDE (parent_key, root_key, table_name);"
                )?;
                writeln!(
                    out,
                    "CREATE INDEX folio_records_d{d}_tbl_idx ON folio_records_d{d} (table_name, record_key) INCLUDE (parent_key, root_key);"
                )?;
                if ds.has_nested_children {
                    writeln!(
                        out,
                        "CREATE INDEX folio_records_d{d}_parent_idx ON folio_records_d{d} (parent_key) INCLUDE (record_key, table_name);"
                    )?;
                }
            }
            if ds.text_rows > 0 {
                if ds.has_nested_children {
                    writeln!(
                        out,
                        "CREATE INDEX leaves_text_d{d}_fhash_idx ON leaves_text_d{d} (field_id, val_hash) INCLUDE (record_key, parent_key);"
                    )?;
                    writeln!(
                        out,
                        "CREATE INDEX leaves_text_d{d}_fnorm_idx ON leaves_text_d{d} (field_id, norm_hash) INCLUDE (record_key, parent_key);"
                    )?;
                    writeln!(
                        out,
                        "CREATE INDEX leaves_text_d{d}_frec_idx ON leaves_text_d{d} (field_id, record_key) INCLUDE (parent_key);"
                    )?;
                    writeln!(
                        out,
                        "CREATE INDEX leaves_text_d{d}_fpar_idx ON leaves_text_d{d} (field_id, parent_key) INCLUDE (record_key);"
                    )?;
                } else {
                    writeln!(
                        out,
                        "CREATE INDEX leaves_text_d{d}_fhash_idx ON leaves_text_d{d} (field_id, val_hash) INCLUDE (record_key);"
                    )?;
                    writeln!(
                        out,
                        "CREATE INDEX leaves_text_d{d}_fnorm_idx ON leaves_text_d{d} (field_id, norm_hash) INCLUDE (record_key);"
                    )?;
                    writeln!(
                        out,
                        "CREATE INDEX leaves_text_d{d}_frec_idx ON leaves_text_d{d} (field_id, record_key);"
                    )?;
                }
                writeln!(
                    out,
                    "CREATE STATISTICS leaves_text_d{d}_fv_stats (ndistinct, dependencies, mcv) ON field_id, val_hash FROM leaves_text_d{d};"
                )?;
                writeln!(
                    out,
                    "CREATE STATISTICS leaves_text_d{d}_fn_stats (ndistinct, dependencies, mcv) ON field_id, norm_hash FROM leaves_text_d{d};"
                )?;
            }
            if ds.num_rows > 0 {
                writeln!(
                    out,
                    "CREATE INDEX leaves_num_d{d}_fval_idx ON leaves_num_d{d} (field_id, val) INCLUDE (record_key, parent_key);"
                )?;
                writeln!(
                    out,
                    "CREATE INDEX leaves_num_d{d}_frec_idx ON leaves_num_d{d} (field_id, record_key) INCLUDE (val, parent_key);"
                )?;
                writeln!(
                    out,
                    "CREATE INDEX leaves_num_d{d}_fnorm_idx ON leaves_num_d{d} (field_id, norm_hash) INCLUDE (record_key);"
                )?;
                writeln!(
                    out,
                    "CREATE STATISTICS leaves_num_d{d}_fv_stats (ndistinct, dependencies, mcv) ON field_id, val FROM leaves_num_d{d};"
                )?;
            }
            if ds.bool_rows > 0 {
                writeln!(
                    out,
                    "CREATE INDEX leaves_bool_d{d}_fval_idx ON leaves_bool_d{d} (field_id, val, record_key) INCLUDE (parent_key);"
                )?;
            }
            if ds.ts_rows > 0 {
                writeln!(
                    out,
                    "CREATE INDEX leaves_ts_d{d}_fval_idx ON leaves_ts_d{d} (field_id, val) INCLUDE (record_key, parent_key);"
                )?;
                writeln!(
                    out,
                    "CREATE INDEX leaves_ts_d{d}_frec_idx ON leaves_ts_d{d} (field_id, record_key) INCLUDE (val, parent_key);"
                )?;
            }
        }
        writeln!(
            out,
            "\nANALYZE folio_datasets, folio_fields, folio_records, leaves_text, leaves_num, leaves_bool, leaves_ts;\n"
        )?;

        // 5. Emit cross-format join discovery helper (`folio_discover_joins`).
        out.write_all(JOIN_DISCOVERY_SQL.as_bytes())?;

        // 6. If hybrid mode is enabled, emit `lake.*` materialized tables + uniform views + auto-indexes!
        if let Some(threshold) = self.config.materialize_threshold {
            self.emit_hybrid_layer(&mut out, threshold)?;
        }

        out.flush()?;
        let _ = fs::remove_dir_all(&self.spool_dir);
        Ok(out)
    }

    fn emit_hybrid_layer<W: Write>(&self, out: &mut W, threshold: u64) -> io::Result<()> {
        writeln!(
            out,
            "-- ============================================================"
        )?;
        writeln!(
            out,
            "-- Folio Hybrid Layer: Materialized Typed Tables + Uniform lake.* Views"
        )?;
        writeln!(
            out,
            "-- Threshold: >= {threshold} records promoted to lake.mat_<entity>"
        )?;
        writeln!(
            out,
            "-- ============================================================"
        )?;
        writeln!(out, "DROP SCHEMA IF EXISTS lake CASCADE;")?;
        writeln!(out, "CREATE SCHEMA lake;\n")?;
        out.write_all(AUTO_INDEX_FN_SQL.as_bytes())?;

        // Group fields by (dataset_id, table_name).
        let mut by_entity: BTreeMap<(i16, String), Vec<&FieldMeta>> = BTreeMap::new();
        for f in &self.fields {
            by_entity
                .entry((f.dataset_id, f.table_name.clone()))
                .or_default()
                .push(f);
        }

        let mut used_rel_names: HashSet<String> = HashSet::new();

        for ((dataset_id, table_name), entity_fields) in &by_entity {
            let (rec_count, has_parent_links) = self
                .table_stats
                .get(&(*dataset_id, table_name.clone()))
                .copied()
                .unwrap_or((0, false));
            if rec_count == 0 || entity_fields.is_empty() {
                continue;
            }

            // Pick one dominant data_type per field_path (highest row_count).
            let mut by_path: HashMap<&str, &FieldMeta> = HashMap::new();
            for &f in entity_fields {
                by_path
                    .entry(f.field_path.as_str())
                    .and_modify(|cur| {
                        if f.row_count > cur.row_count {
                            *cur = f;
                        }
                    })
                    .or_insert(f);
            }

            let mut cols: Vec<&FieldMeta> = by_path.into_values().collect();
            cols.sort_by(|a, b| {
                b.row_count
                    .cmp(&a.row_count)
                    .then_with(|| a.field_path.cmp(&b.field_path))
            });

            let promote = rec_count >= threshold;
            let min_rows = if promote {
                ((rec_count as f64) * self.config.dense_fill_ratio).ceil() as u64
            } else {
                1
            };
            let selected: Vec<&FieldMeta> = cols
                .iter()
                .copied()
                .filter(|f| f.row_count >= min_rows.max(1))
                .take(self.config.max_materialized_columns)
                .collect();
            let selected = if selected.is_empty() {
                cols.into_iter()
                    .take(self.config.max_materialized_columns)
                    .collect()
            } else {
                selected
            };

            let overflow_count = entity_fields.len().saturating_sub(selected.len());
            let base_rel = unique_pg_ident(&sanitize_pg_ident(table_name), &mut used_rel_names);

            // Partition selected columns by type_code.
            let mut used_cols: HashSet<String> = HashSet::from([
                "record_key".to_owned(),
                "parent_key".to_owned(),
                "root_key".to_owned(),
            ]);
            let mut col_specs: Vec<(String, &FieldMeta)> = Vec::with_capacity(selected.len());
            for f in &selected {
                let col_name = unique_pg_ident(&sanitize_pg_ident(&f.field_path), &mut used_cols);
                col_specs.push((col_name, f));
            }

            let pivot_sql = build_entity_pivot_sql(*dataset_id, table_name, &col_specs);
            let q_view = quote_ident(&base_rel);

            if promote {
                let mat_name = format!("mat_{base_rel}");
                let q_mat = quote_ident(&mat_name);
                writeln!(out, "CREATE TABLE lake.{q_mat} AS\n{pivot_sql};")?;
                writeln!(
                    out,
                    "CREATE UNIQUE INDEX {} ON lake.{q_mat} (record_key);",
                    quote_ident(&format!("{mat_name}_rk_idx"))
                )?;
                if has_parent_links {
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
                    "INSERT INTO folio_entities (dataset_id, table_name, view_name, materialized, record_count, typed_columns, overflow_fields) VALUES ({dataset_id}, {}, {}, true, {rec_count}, {}, {overflow_count});\n",
                    sql_lit(table_name),
                    sql_lit(&format!("lake.{base_rel}")),
                    col_specs.len(),
                )?;
            } else {
                writeln!(out, "CREATE VIEW lake.{q_view} AS\n{pivot_sql};")?;
                writeln!(
                    out,
                    "INSERT INTO folio_entities (dataset_id, table_name, view_name, materialized, record_count, typed_columns, overflow_fields) VALUES ({dataset_id}, {}, {}, false, {rec_count}, {}, {overflow_count});\n",
                    sql_lit(table_name),
                    sql_lit(&format!("lake.{base_rel}")),
                    col_specs.len(),
                )?;
            }
        }
        writeln!(out, "ANALYZE folio_entities;\n")?;
        Ok(())
    }
}

fn build_entity_pivot_sql(
    dataset_id: i16,
    table_name: &str,
    cols: &[(String, &FieldMeta)],
) -> String {
    // Fast path for single-column entities (e.g. scalar child arrays / XML tag lists):
    // avoids GROUP BY so PostgreSQL pushes filters & parent_key joins directly into B-tree indexes.
    if cols.len() == 1 {
        let (col, f) = &cols[0];
        let qcol = quote_ident(col);
        let tbl = match f.data_type {
            0 => "leaves_text",
            1 => "leaves_num",
            2 => "leaves_bool",
            3 => "leaves_ts",
            _ => unreachable!(),
        };
        return format!(
            "SELECT\n    l.record_key,\n    l.parent_key,\n    r.root_key,\n    l.val AS {qcol}\nFROM {tbl} l\nJOIN folio_records r ON r.dataset_id = {dataset_id} AND r.record_key = l.record_key\nWHERE l.dataset_id = {dataset_id} AND l.field_id = {}",
            f.field_id
        );
    }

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
    let mut non_empty_checks = Vec::new();
    let mut selects = vec![
        "    r.record_key".to_owned(),
        "    r.parent_key".to_owned(),
        "    r.root_key".to_owned(),
    ];

    if !text_cols.is_empty() {
        let ids = join_ids(&text_cols);
        let proj = text_cols
            .iter()
            .map(|(col, f)| {
                format!(
                    "        max(val) FILTER (WHERE field_id = {}) AS {}",
                    f.field_id,
                    quote_ident(col)
                )
            })
            .collect::<Vec<_>>()
            .join(",\n");
        ctes.push(format!(
            "t_piv AS (\n    SELECT record_key,\n{proj}\n    FROM leaves_text\n    WHERE dataset_id = {dataset_id} AND field_id IN ({ids})\n    GROUP BY record_key\n)"
        ));
        joins.push(format!(
            "{join_kw} t_piv ON t_piv.record_key = r.record_key"
        ));
        non_empty_checks.push("t_piv.record_key IS NOT NULL");
        for (col, _) in &text_cols {
            selects.push(format!("    t_piv.{}", quote_ident(col)));
        }
    }

    if !num_cols.is_empty() {
        let ids = join_ids(&num_cols);
        let proj = num_cols
            .iter()
            .map(|(col, f)| {
                format!(
                    "        max(val) FILTER (WHERE field_id = {}) AS {}",
                    f.field_id,
                    quote_ident(col)
                )
            })
            .collect::<Vec<_>>()
            .join(",\n");
        ctes.push(format!(
            "n_piv AS (\n    SELECT record_key,\n{proj}\n    FROM leaves_num\n    WHERE dataset_id = {dataset_id} AND field_id IN ({ids})\n    GROUP BY record_key\n)"
        ));
        joins.push(format!(
            "{join_kw} n_piv ON n_piv.record_key = r.record_key"
        ));
        non_empty_checks.push("n_piv.record_key IS NOT NULL");
        for (col, _) in &num_cols {
            selects.push(format!("    n_piv.{}", quote_ident(col)));
        }
    }

    if !bool_cols.is_empty() {
        let ids = join_ids(&bool_cols);
        let proj = bool_cols
            .iter()
            .map(|(col, f)| {
                format!(
                    "        bool_or(val) FILTER (WHERE field_id = {}) AS {}",
                    f.field_id,
                    quote_ident(col)
                )
            })
            .collect::<Vec<_>>()
            .join(",\n");
        ctes.push(format!(
            "b_piv AS (\n    SELECT record_key,\n{proj}\n    FROM leaves_bool\n    WHERE dataset_id = {dataset_id} AND field_id IN ({ids})\n    GROUP BY record_key\n)"
        ));
        joins.push(format!(
            "{join_kw} b_piv ON b_piv.record_key = r.record_key"
        ));
        non_empty_checks.push("b_piv.record_key IS NOT NULL");
        for (col, _) in &bool_cols {
            selects.push(format!("    b_piv.{}", quote_ident(col)));
        }
    }

    if !ts_cols.is_empty() {
        let ids = join_ids(&ts_cols);
        let proj = ts_cols
            .iter()
            .map(|(col, f)| {
                format!(
                    "        max(val) FILTER (WHERE field_id = {}) AS {}",
                    f.field_id,
                    quote_ident(col)
                )
            })
            .collect::<Vec<_>>()
            .join(",\n");
        ctes.push(format!(
            "ts_piv AS (\n    SELECT record_key,\n{proj}\n    FROM leaves_ts\n    WHERE dataset_id = {dataset_id} AND field_id IN ({ids})\n    GROUP BY record_key\n)"
        ));
        joins.push(format!(
            "{join_kw} ts_piv ON ts_piv.record_key = r.record_key"
        ));
        non_empty_checks.push("ts_piv.record_key IS NOT NULL");
        for (col, _) in &ts_cols {
            selects.push(format!("    ts_piv.{}", quote_ident(col)));
        }
    }

    let with_clause = if ctes.is_empty() {
        String::new()
    } else {
        format!("WITH {}\n", ctes.join(",\n"))
    };
    let join_clause = if joins.is_empty() {
        String::new()
    } else {
        format!("\n{}", joins.join("\n"))
    };
    let non_empty_where = if type_count > 1 {
        format!("\n  AND ({})", non_empty_checks.join(" OR "))
    } else {
        String::new()
    };

    format!(
        "{with_clause}SELECT\n{}\nFROM folio_records r{join_clause}\nWHERE r.dataset_id = {dataset_id} AND r.table_name = {}{non_empty_where}",
        selects.join(",\n"),
        sql_lit(table_name)
    )
}

fn join_ids(cols: &[&(String, &FieldMeta)]) -> String {
    cols.iter()
        .map(|(_, f)| f.field_id.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn sanitize_pg_ident(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 4);
    for ch in raw.chars() {
        match ch {
            '@' => out.push_str("at_"),
            '$' => out.push_str("dol_"),
            c if c.is_ascii_alphanumeric() || c == '_' => out.push(c.to_ascii_lowercase()),
            _ => out.push('_'),
        }
    }
    let trimmed = out.trim_matches('_');
    let mut cleaned = if trimmed.is_empty() {
        "col".to_owned()
    } else if trimmed.as_bytes()[0].is_ascii_digit() {
        format!("c_{trimmed}")
    } else {
        trimmed.to_owned()
    };
    // PostgreSQL identifier limit is 63 bytes; leave headroom for prefixes/suffixes (`mat_`, `_rk_idx`).
    if cleaned.len() > 50 {
        let hash_suffix = format!("{:08x}", (crate::h64(raw.as_bytes()) as u64) & 0xffff_ffff);
        cleaned.truncate(41);
        cleaned.push('_');
        cleaned.push_str(&hash_suffix);
    }
    cleaned
}

pub(crate) fn unique_pg_ident(base: &str, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_owned()) {
        return base.to_owned();
    }
    for i in 2.. {
        let candidate = format!("{base}_{i}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!()
}

pub(crate) fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub(crate) fn sql_lit(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

#[inline]
fn write_opt_key<W: Write>(writer: &mut W, key: Option<&str>) -> io::Result<()> {
    match key {
        Some(k) => writer.write_all(k.as_bytes()),
        None => writer.write_all(b"\\N"),
    }
}

/// Strict validator for ISO-8601 timestamps with explicit timezone (`Z` or `±HH:MM`) so PostgreSQL
/// `COPY ... TIMESTAMPTZ` never fails on malformed dates.
pub(crate) fn is_iso8601_timestamp(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 20 || b.len() > 35 {
        return false;
    }
    if b[4] != b'-'
        || b[7] != b'-'
        || (b[10] != b'T' && b[10] != b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return false;
    }
    let parse2 = |i: usize| -> Option<u32> {
        let d0 = b[i].checked_sub(b'0')?;
        let d1 = b[i + 1].checked_sub(b'0')?;
        if d0 > 9 || d1 > 9 {
            return None;
        }
        Some(u32::from(d0) * 10 + u32::from(d1))
    };
    let Some(y0) = parse2(0) else { return false };
    let Some(y1) = parse2(2) else { return false };
    let year = y0 * 100 + y1;
    let Some(month) = parse2(5) else { return false };
    let Some(day) = parse2(8) else { return false };
    let Some(hour) = parse2(11) else { return false };
    let Some(min) = parse2(14) else { return false };
    let Some(sec) = parse2(17) else { return false };

    if year < 1000 || !(1..=12).contains(&month) || hour > 23 || min > 59 || sec > 59 {
        return false;
    }
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => return false,
    };
    if day < 1 || day > max_day {
        return false;
    }

    let mut pos = 19;
    if pos < b.len() && b[pos] == b'.' {
        pos += 1;
        let frac_start = pos;
        while pos < b.len() && b[pos].is_ascii_digit() {
            pos += 1;
        }
        if pos == frac_start || pos - frac_start > 9 {
            return false;
        }
    }
    if pos >= b.len() {
        return false;
    }
    match b[pos] {
        b'Z' | b'z' => pos + 1 == b.len(),
        b'+' | b'-' => {
            if pos + 6 != b.len() || b[pos + 3] != b':' {
                return false;
            }
            let Some(tz_h) = parse2(pos + 1) else {
                return false;
            };
            let Some(tz_m) = parse2(pos + 4) else {
                return false;
            };
            tz_h <= 14 && tz_m <= 59
        }
        _ => false,
    }
}

fn stream_file_into<W: Write>(path: &Path, out: &mut W) -> io::Result<()> {
    let mut reader = BufReader::with_capacity(256 * 1024, File::open(path)?);
    io::copy(&mut reader, out)?;
    Ok(())
}

const TYPED_SCHEMA: &str = "\
DROP TABLE IF EXISTS leaves_text, leaves_num, leaves_bool, leaves_ts, folio_records, folio_fields, folio_entities, folio_datasets CASCADE;\n\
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
CREATE TABLE folio_records (\n\
    dataset_id SMALLINT NOT NULL,\n\
    record_key UUID NOT NULL,\n\
    parent_key UUID,\n\
    root_key UUID NOT NULL,\n\
    table_name TEXT NOT NULL\n\
) PARTITION BY LIST (dataset_id);\n\
\n\
CREATE TABLE leaves_text (\n\
    dataset_id SMALLINT NOT NULL,\n\
    field_id INT NOT NULL,\n\
    record_key UUID NOT NULL,\n\
    parent_key UUID,\n\
    val TEXT NOT NULL,\n\
    val_hash BIGINT NOT NULL,\n\
    norm_hash BIGINT NOT NULL\n\
) PARTITION BY LIST (dataset_id);\n\
\n\
CREATE TABLE leaves_num (\n\
    dataset_id SMALLINT NOT NULL,\n\
    field_id INT NOT NULL,\n\
    record_key UUID NOT NULL,\n\
    parent_key UUID,\n\
    val NUMERIC NOT NULL,\n\
    raw_text TEXT NOT NULL,\n\
    norm_hash BIGINT NOT NULL\n\
) PARTITION BY LIST (dataset_id);\n\
\n\
CREATE TABLE leaves_bool (\n\
    dataset_id SMALLINT NOT NULL,\n\
    field_id INT NOT NULL,\n\
    record_key UUID NOT NULL,\n\
    parent_key UUID,\n\
    val BOOLEAN NOT NULL\n\
) PARTITION BY LIST (dataset_id);\n\
\n\
CREATE TABLE leaves_ts (\n\
    dataset_id SMALLINT NOT NULL,\n\
    field_id INT NOT NULL,\n\
    record_key UUID NOT NULL,\n\
    parent_key UUID,\n\
    val TIMESTAMPTZ NOT NULL,\n\
    raw_text TEXT NOT NULL\n\
) PARTITION BY LIST (dataset_id);\n\
\n\
CREATE OR REPLACE FUNCTION folio_h64(TEXT) RETURNS BIGINT\n\
LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE\n\
AS $$ SELECT ('x' || encode(substr(sha256(convert_to($1, 'UTF8')), 1, 8), 'hex'))::bit(64)::bigint $$;\n\n";

pub(crate) const AUTO_INDEX_FN_SQL: &str = "\
CREATE OR REPLACE FUNCTION folio_auto_index(target_schema TEXT, target_table TEXT, max_indexes INT DEFAULT 8)\n\
RETURNS INT LANGUAGE plpgsql AS $$\n\
DECLARE\n\
    rec RECORD;\n\
    created INT := 0;\n\
    idx_name TEXT;\n\
BEGIN\n\
    FOR rec IN\n\
        SELECT s.attname, a.atttypid::regtype::text AS typ, s.n_distinct, s.null_frac, s.avg_width,\n\
               CASE\n\
                 WHEN s.n_distinct < -0.05 OR s.n_distinct > 500 THEN 1\n\
                 WHEN a.atttypid::regtype::text IN ('numeric', 'timestamp with time zone') THEN 2\n\
                 WHEN s.n_distinct BETWEEN 2 AND 500 THEN 3\n\
                 ELSE 4\n\
               END AS priority\n\
        FROM pg_stats s\n\
        JOIN pg_class c ON c.relname = s.tablename\n\
        JOIN pg_namespace n ON n.oid = c.relnamespace AND n.nspname = s.schemaname\n\
        JOIN pg_attribute a ON a.attrelid = c.oid AND a.attname = s.attname\n\
        WHERE s.schemaname = target_schema\n\
          AND s.tablename = target_table\n\
          AND s.attname NOT IN ('record_key', 'parent_key', 'root_key')\n\
          AND s.null_frac < 0.90\n\
          AND s.avg_width <= 64\n\
          AND (s.n_distinct < -0.01 OR s.n_distinct >= 2)\n\
        ORDER BY priority ASC, abs(s.n_distinct) DESC\n\
        LIMIT max_indexes\n\
    LOOP\n\
        idx_name := left(target_table || '_' || rec.attname, 56) || '_aidx';\n\
        EXECUTE format('CREATE INDEX IF NOT EXISTS %I ON %I.%I (%I)', idx_name, target_schema, target_table, rec.attname);\n\
        created := created + 1;\n\
    END LOOP;\n\
    RETURN created;\n\
END;\n\
$$;\n\n";

const JOIN_DISCOVERY_SQL: &str = "\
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
                SELECT norm_hash FROM leaves_text\n\
                WHERE cf.data_type = 0 AND dataset_id = cf.dataset_id AND field_id = cf.field_id\n\
                  AND octet_length(val) BETWEEN 2 AND 48\n\
                LIMIT sample_cap * 3\n\
            ) t\n\
            UNION\n\
            SELECT DISTINCT norm_hash FROM (\n\
                SELECT norm_hash FROM leaves_num\n\
                WHERE cf.data_type = 1 AND dataset_id = cf.dataset_id AND field_id = cf.field_id\n\
                LIMIT sample_cap * 3\n\
            ) n\n\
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

pub fn leaves_to_sql<'a>(leaf_sets: impl IntoIterator<Item = &'a [Leaf]>) -> io::Result<String> {
    let mut writer = SqlWriter::new(Vec::new())?;
    for leaves in leaf_sets {
        writer.write_leaves(leaves)?;
    }
    let bytes = writer.finish()?;
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

pub fn leaves_to_insert_sql<'a>(
    leaf_sets: impl IntoIterator<Item = &'a [Leaf]>,
) -> io::Result<String> {
    let mut writer = InsertSqlWriter::new(Vec::new())?;
    for leaves in leaf_sets {
        writer.write_leaves(leaves)?;
    }
    let bytes = writer.finish()?;
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn missing_keys_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "PostgreSQL output needs record keys; map without skip_stable_keys",
    )
}

fn require_keys(leaves: &[Leaf]) -> io::Result<()> {
    if leaves.iter().any(|leaf| leaf.key.is_empty()) {
        return Err(missing_keys_error());
    }
    Ok(())
}

#[inline]
fn data_type_str(dt: DataType) -> &'static str {
    match dt {
        DataType::Boolean => "boolean",
        DataType::Number => "number",
        DataType::String => "string",
    }
}

fn write_sql_literal<W: Write>(writer: &mut W, value: &str) -> io::Result<()> {
    writer.write_all(b"'")?;
    let bytes = value.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\'' {
            if i > start {
                writer.write_all(&bytes[start..i])?;
            }
            writer.write_all(b"''")?;
            start = i + 1;
        }
    }
    if start < bytes.len() {
        writer.write_all(&bytes[start..])?;
    }
    writer.write_all(b"'")
}

#[inline]
pub(crate) fn write_copy_escaped<W: Write>(writer: &mut W, value: &str) -> io::Result<()> {
    let bytes = value.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let replacement: Option<&[u8]> = match b {
            0 => Some(b""),
            b'\\' => Some(b"\\\\"),
            b'\t' => Some(b"\\t"),
            b'\n' => Some(b"\\n"),
            b'\r' => Some(b"\\r"),
            _ => None,
        };
        if let Some(esc) = replacement {
            if i > start {
                writer.write_all(&bytes[start..i])?;
            }
            if !esc.is_empty() {
                writer.write_all(esc)?;
            }
            start = i + 1;
        }
    }
    if start < bytes.len() {
        writer.write_all(&bytes[start..])?;
    }
    Ok(())
}

#[inline]
pub(crate) fn clean_name_cow(value: &str) -> Cow<'_, str> {
    if !value.contains("__") {
        return if is_md5(value) {
            Cow::Borrowed("")
        } else {
            Cow::Borrowed(value)
        };
    }
    if !value.split("__").any(is_md5) {
        return Cow::Borrowed(value);
    }
    Cow::Owned(
        value
            .split("__")
            .filter(|part| !is_md5(part))
            .collect::<Vec<_>>()
            .join("__"),
    )
}

#[inline]
fn is_md5(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use crate::{Config, Mapper};

    use super::*;

    #[test]
    fn writes_postgres_copy_data() {
        let leaves = Mapper::new(Config::default())
            .map_json("report", b"{\"text\":\"one\\ttwo\"}")
            .unwrap();
        let sql = leaves_to_sql([leaves.as_slice()]).unwrap();

        assert!(sql.contains("CREATE TABLE nodes"));
        assert!(sql.contains("one\\ttwo"));
        assert!(sql.contains("\\.\n"));
        assert!(sql.contains("CREATE OR REPLACE FUNCTION folio_h64"));
        assert!(sql.trim_end().ends_with("(path_hash, value_hash);"));
    }

    #[test]
    fn refuses_rows_without_keys() {
        let config = Config {
            skip_stable_keys: true,
            ..Config::default()
        };
        let leaves = Mapper::new(config)
            .map_json("report", br#"{"a":"1"}"#)
            .unwrap();
        let error = leaves_to_sql([leaves.as_slice()]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn writes_postgres_insert_data() {
        let leaves = Mapper::new(Config::default())
            .map_json("report", br#"{"text":"Jamie's report"}"#)
            .unwrap();
        let sql = leaves_to_insert_sql([leaves.as_slice()]).unwrap();

        assert!(sql.contains("CREATE TABLE nodes"));
        assert!(sql.contains("'Jamie''s report'"));
        assert!(sql.contains("INSERT INTO nodes"));
    }

    #[test]
    fn detects_valid_iso8601_timestamps_only() {
        assert!(is_iso8601_timestamp("2025-01-15T15:00:00Z"));
        assert!(is_iso8601_timestamp("2025-01-15T15:00:00.123456+01:00"));
        assert!(!is_iso8601_timestamp("2025-02-30T15:00:00Z"));
        assert!(!is_iso8601_timestamp("2025-01-15"));
        assert!(!is_iso8601_timestamp("not-a-timestamp-at-all"));
    }

    #[test]
    fn hybrid_writer_emits_partitions_views_and_materialized_tables() {
        let mapper = Mapper::new(Config::default());
        let mut writer = TypedLeavesWriter::with_config(LakeConfig::hybrid(2)).unwrap();
        writer.begin_dataset("orders").unwrap();
        let csv =
            b"id,amount,created_at\n1,10.5,2025-01-15T15:00:00Z\n2,25.0,2025-01-16T09:30:00Z\n";
        mapper
            .stream_delimited("orders", &csv[..], b',', None, |leaf| {
                writer.write_leaf_ref(leaf)
            })
            .unwrap();
        let bytes = writer.finish_into(Vec::new()).unwrap();
        let sql = String::from_utf8(bytes).unwrap();

        assert!(sql.contains("CREATE TABLE leaves_text_d1 PARTITION OF leaves_text"));
        assert!(sql.contains("CREATE TABLE leaves_ts_d1 PARTITION OF leaves_ts"));
        assert!(sql.contains("CREATE TABLE lake.\"mat_orders\" AS"));
        assert!(sql.contains("CREATE VIEW lake.\"orders\" AS SELECT * FROM lake.\"mat_orders\""));
        assert!(sql.contains("folio_auto_index('lake', 'mat_orders')"));
        assert!(sql.contains("CREATE OR REPLACE FUNCTION folio_discover_joins"));
    }
}
