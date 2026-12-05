use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum};
use json2leaf::{
    Config, DirectLakeWriter, Graph, InsertSqlWriter, LakeConfig, LeafRef, Mapper, SqlLayout,
    SqlWriter, TypedLeavesWriter,
};
#[cfg(feature = "parquet")]
use json2leaf::ParquetLakeWriter;
use walkdir::WalkDir;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Format {
    Dot,
    Json,
    Sql,
    #[cfg(feature = "parquet")]
    Parquet,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum SqlMode {
    Copy,
    Insert,
    /// Transactional incremental upsert (`COPY` temp -> `ON CONFLICT DO UPDATE`) for `--sql-layout direct-lake`.
    Delta,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum LayoutArg {
    /// Original single-table `nodes` layout (4 indexes).
    Nodes,
    /// Single-table `nodes` with covering indexes, partial `_tree` indexes, and extended stats.
    NodesOpt,
    /// Dictionary-coded, dataset-partitioned typed leaf tables (`leaves_text`/`num`/`bool`/`ts`).
    TypedLeaves,
    /// Partitioned typed leaves + automatic materialized typed tables (`lake.mat_*`) and uniform `lake.*` views.
    Hybrid,
    /// Direct-to-typed PG 19 lake (`lake.mat_*`) + slim `rid` search index + sparse `folio_overflow` (zero EAV bloat).
    DirectLake,
}

#[derive(Debug, Parser)]
#[command(version, about)]
struct Arguments {
    /// A JSON, GeoJSON, JSONL, CSV, TSV, or XML file, or a directory containing these files.
    input: PathBuf,

    /// The output file. The default is output.sql for SQL output.
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// The output data format.
    #[arg(short, long, value_enum, default_value_t = Format::Sql)]
    format: Format,

    /// A JSON configuration file.
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// The PostgreSQL load method.
    #[arg(long, value_enum, default_value_t = SqlMode::Copy)]
    sql_mode: SqlMode,

    /// The PostgreSQL schema layout to emit for SQL output.
    #[arg(long, value_enum, default_value_t = LayoutArg::Nodes)]
    sql_layout: LayoutArg,

    /// Override the root source/table name instead of using each file's stem.
    #[arg(long)]
    source_name: Option<String>,

    /// Store scalar arrays (and nested coordinate arrays like GeoJSON) as single JSON leaves.
    #[arg(long, default_value_t = false)]
    compact_scalar_arrays: bool,

    /// Optional null sentinel string for CSV/TSV files (for example `\\N` in IMDb TSVs).
    #[arg(long)]
    null_sentinel: Option<String>,

    /// Record count threshold for auto-materializing typed tables in `--sql-layout hybrid`.
    #[arg(long, default_value_t = 2_000)]
    materialize_threshold: u64,

    /// Starting 0-based row offset when generating transactional CSV/TSV delta upserts (`--sql-mode delta`).
    #[arg(long, default_value_t = 0)]
    delta_offset: u64,
}

fn main() -> Result<()> {
    let arguments = Arguments::parse();
    let mut config = load_config(arguments.config.as_deref())?;
    if arguments.compact_scalar_arrays {
        config.compact_scalar_arrays = true;
    }
    let mapper = Mapper::new(config);
    let files = input_files(&arguments.input)?;
    if files.is_empty() {
        bail!("the input contains zero supported files");
    }

    let default_output = match arguments.format {
        Format::Sql => Some(PathBuf::from("output.sql")),
        #[cfg(feature = "parquet")]
        Format::Parquet => Some(PathBuf::from("folio_parquet")),
        Format::Dot | Format::Json => None,
    };
    let output = arguments.output.as_ref().or(default_output.as_ref());

    match arguments.format {
        Format::Sql => stream_sql(
            output.expect("SQL has a default output"),
            &mapper,
            &files,
            arguments.source_name.as_deref(),
            arguments.null_sentinel.as_deref(),
            arguments.sql_mode,
            arguments.sql_layout,
            arguments.materialize_threshold,
            arguments.delta_offset,
        )?,
        #[cfg(feature = "parquet")]
        Format::Parquet => stream_parquet(
            output.expect("Parquet has a default output directory"),
            &mapper,
            &files,
            arguments.source_name.as_deref(),
            arguments.null_sentinel.as_deref(),
        )?,
        Format::Dot => {
            let mut graph = Graph::new("schema");
            for path in &files {
                let name = arguments
                    .source_name
                    .clone()
                    .map_or_else(|| source_name(path), Ok)?;
                let leaves = map_file(&mapper, path, &name)?;
                graph.add_subgraph(&name, &leaves);
            }
            write_output(output, graph.to_dot().as_bytes())?;
        }
        Format::Json => {
            let mut mapped = Vec::with_capacity(files.len());
            for path in &files {
                let name = arguments
                    .source_name
                    .clone()
                    .map_or_else(|| source_name(path), Ok)?;
                mapped.push((name.clone(), map_file(&mapper, path, &name)?));
            }
            let json = serde_json::to_vec_pretty(&mapped)?;
            write_output(output, &json)?;
        }
    }

    eprintln!("Mapped {} file(s).", files.len());
    Ok(())
}

fn load_config(path: Option<&Path>) -> Result<Config> {
    let Some(path) = path else {
        return Ok(Config::default());
    };
    let input = fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    serde_json::from_slice(&input).with_context(|| format!("failed to parse {}", path.display()))
}

fn input_files(input: &Path) -> Result<Vec<PathBuf>> {
    if input.is_file() {
        return if supported(input) {
            Ok(vec![input.to_owned()])
        } else {
            bail!("{} has an unsupported file type", input.display())
        };
    }
    if !input.is_dir() {
        bail!("missing input path: {}", input.display());
    }

    let mut files = WalkDir::new(input)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file() && supported(entry.path()))
        .map(walkdir::DirEntry::into_path)
        .collect::<Vec<_>>();
    files.sort();
    Ok(files)
}

fn supported(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "json" | "geojson" | "jsonl" | "ndjson" | "csv" | "tsv" | "xml"
            )
        })
}

fn source_name(path: &Path) -> Result<String> {
    path.file_stem()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .with_context(|| format!("{} has an invalid file name", path.display()))
}

fn map_file(mapper: &Mapper, path: &Path, name: &str) -> Result<Vec<json2leaf::Leaf>> {
    let input = fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    match path.extension().and_then(|extension| extension.to_str()) {
        Some(extension) if extension.eq_ignore_ascii_case("xml") => {
            let text = std::str::from_utf8(&input)
                .with_context(|| format!("{} has invalid UTF-8 XML", path.display()))?;
            mapper
                .map_xml(name, text)
                .with_context(|| format!("failed to parse {}", path.display()))
        }
        _ => mapper
            .map_json(name, &input)
            .with_context(|| format!("failed to parse {}", path.display())),
    }
}

fn stream_file<F>(
    mapper: &Mapper,
    path: &Path,
    name: &str,
    null_sentinel: Option<&str>,
    mut on_leaf: F,
) -> Result<()>
where
    F: FnMut(LeafRef<'_>) -> std::io::Result<()>,
{
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "xml" => {
            let text = fs::read_to_string(path)
                .with_context(|| format!("failed to read {}", path.display()))?;
            mapper
                .stream_xml(name, &text, &mut on_leaf)
                .with_context(|| format!("failed to parse {}", path.display()))?;
        }
        "jsonl" | "ndjson" => {
            let file =
                File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
            let reader = BufReader::with_capacity(256 * 1024, file);
            mapper
                .stream_jsonl(name, reader, &mut on_leaf)
                .with_context(|| format!("failed to parse {}", path.display()))?;
        }
        "csv" => {
            let file =
                File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
            let reader = BufReader::with_capacity(256 * 1024, file);
            mapper
                .stream_delimited(name, reader, b',', null_sentinel, &mut on_leaf)
                .with_context(|| format!("failed to parse {}", path.display()))?;
        }
        "tsv" => {
            let file =
                File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
            let reader = BufReader::with_capacity(256 * 1024, file);
            mapper
                .stream_delimited(name, reader, b'\t', null_sentinel, &mut on_leaf)
                .with_context(|| format!("failed to parse {}", path.display()))?;
        }
        _ => {
            let input =
                fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
            mapper
                .stream_json(name, &input, &mut on_leaf)
                .with_context(|| format!("failed to parse {}", path.display()))?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn stream_sql(
    output_path: &Path,
    mapper: &Mapper,
    files: &[PathBuf],
    source_override: Option<&str>,
    null_sentinel: Option<&str>,
    mode: SqlMode,
    layout: LayoutArg,
    materialize_threshold: u64,
    delta_offset: u64,
) -> Result<()> {
    let file = File::create(output_path)
        .with_context(|| format!("failed to create {}", output_path.display()))?;
    let mut buf = BufWriter::with_capacity(256 * 1024, file);

    if matches!(mode, SqlMode::Delta) {
        for path in files {
            let name =
                source_override.map_or_else(|| source_name(path), |s| Ok(s.to_owned()))?;
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let delimiter = match ext.as_str() {
                "csv" => b',',
                "tsv" => b'\t',
                _ => bail!(
                    "--sql-mode delta currently supports CSV and TSV files (got {})",
                    path.display()
                ),
            };
            let f = File::open(path)
                .with_context(|| format!("failed to open {}", path.display()))?;
            let reader = BufReader::with_capacity(256 * 1024, f);
            DirectLakeWriter::write_delimited_delta(
                &name,
                reader,
                delimiter,
                null_sentinel,
                delta_offset,
                &mut buf,
            )
            .with_context(|| format!("failed to generate delta for {}", path.display()))?;
        }
        buf.flush()?;
        return Ok(());
    }

    match layout {
        LayoutArg::DirectLake => {
            let mut writer = DirectLakeWriter::new()?;
            for path in files {
                let name =
                    source_override.map_or_else(|| source_name(path), |s| Ok(s.to_owned()))?;
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                match ext.as_str() {
                    "csv" | "tsv" => {
                        let delim = if ext == "tsv" { b'\t' } else { b',' };
                        let f = File::open(path)
                            .with_context(|| format!("failed to open {}", path.display()))?;
                        let reader = BufReader::with_capacity(256 * 1024, f);
                        writer
                            .ingest_delimited(&name, reader, delim, null_sentinel)
                            .with_context(|| format!("failed to ingest {}", path.display()))?;
                    }
                    _ => {
                        writer
                            .ingest_nested(&name, |on_leaf| {
                                stream_file(mapper, path, &name, null_sentinel, |leaf| {
                                    on_leaf(leaf)
                                })
                                .map_err(std::io::Error::other)
                            })
                            .with_context(|| format!("failed to ingest {}", path.display()))?;
                    }
                }
            }
            writer.finish_into(buf)?;
        }
        LayoutArg::TypedLeaves | LayoutArg::Hybrid => {
            let lake_config = match layout {
                LayoutArg::Hybrid => LakeConfig::hybrid(materialize_threshold),
                LayoutArg::TypedLeaves => LakeConfig::default(),
                _ => unreachable!(),
            };
            let mut writer = TypedLeavesWriter::with_config(lake_config)?;
            for path in files {
                let name =
                    source_override.map_or_else(|| source_name(path), |s| Ok(s.to_owned()))?;
                writer.begin_dataset(&name)?;
                stream_file(mapper, path, &name, null_sentinel, |leaf| {
                    writer.write_leaf_ref(leaf)
                })?;
            }
            writer.finish_into(buf)?;
        }
        LayoutArg::Nodes | LayoutArg::NodesOpt => {
            let sql_layout = match layout {
                LayoutArg::Nodes => SqlLayout::Nodes,
                LayoutArg::NodesOpt => SqlLayout::NodesOpt,
                _ => unreachable!(),
            };
            match mode {
                SqlMode::Copy => {
                    let mut writer = SqlWriter::with_layout(buf, sql_layout)?;
                    for path in files {
                        let name = source_override
                            .map_or_else(|| source_name(path), |s| Ok(s.to_owned()))?;
                        stream_file(mapper, path, &name, null_sentinel, |leaf| {
                            writer.write_leaf_ref(leaf)
                        })?;
                    }
                    writer.finish()?;
                }
                SqlMode::Insert => {
                    let mut writer = InsertSqlWriter::with_layout(buf, sql_layout)?;
                    for path in files {
                        let name = source_override
                            .map_or_else(|| source_name(path), |s| Ok(s.to_owned()))?;
                        stream_file(mapper, path, &name, null_sentinel, |leaf| {
                            writer.write_leaf_ref(leaf)
                        })?;
                    }
                    writer.finish()?;
                }
                SqlMode::Delta => unreachable!(),
            }
        }
    }
    Ok(())
}

#[cfg(feature = "parquet")]
fn stream_parquet(
    out_dir: &Path,
    mapper: &Mapper,
    files: &[PathBuf],
    source_override: Option<&str>,
    null_sentinel: Option<&str>,
) -> Result<()> {
    let mut writer = ParquetLakeWriter::new(out_dir)?;
    for path in files {
        let name = source_override.map_or_else(|| source_name(path), |s| Ok(s.to_owned()))?;
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match ext.as_str() {
            "csv" | "tsv" => {
                let delim = if ext == "tsv" { b'\t' } else { b',' };
                let f = File::open(path)
                    .with_context(|| format!("failed to open {}", path.display()))?;
                let reader = BufReader::with_capacity(256 * 1024, f);
                writer
                    .ingest_delimited(&name, reader, delim, null_sentinel)
                    .with_context(|| format!("failed to write parquet for {}", path.display()))?;
            }
            _ => {
                writer
                    .ingest_nested(&name, |on_leaf| {
                        stream_file(mapper, path, &name, null_sentinel, |leaf| on_leaf(leaf))
                            .map_err(std::io::Error::other)
                    })
                    .with_context(|| format!("failed to write parquet for {}", path.display()))?;
            }
        }
    }
    writer.finish()?;
    Ok(())
}

fn write_output(path: Option<&PathBuf>, bytes: &[u8]) -> Result<()> {
    if let Some(path) = path {
        fs::write(path, bytes).with_context(|| format!("failed to write {}", path.display()))?;
    } else {
        std::io::stdout().lock().write_all(bytes)?;
    }
    Ok(())
}
