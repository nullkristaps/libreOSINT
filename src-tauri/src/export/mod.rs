//! Graph export: JSON, GraphML, CSV (entities + links) and a Markdown report, plus PNG images of the canvas.
//! Exports are for sharing results: they never include the AI conversation.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use crate::error::{AppError, AppResult};
use crate::model::{Edge, Entity, EntityType};
use crate::storage::CaseSnapshot;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportFormat {
    Json,
    Graphml,
    Csv,
    Markdown,
}

impl ExportFormat {
    pub fn extensions(self) -> &'static [&'static str] {
        match self {
            ExportFormat::Json => &["json"],
            ExportFormat::Graphml => &["graphml"],
            ExportFormat::Csv => &["csv"],
            ExportFormat::Markdown => &["md", "markdown"],
        }
    }
}

/// Refuse paths whose extension does not match the format, so a stray call can't overwrite other files.
fn check_extension(path: &Path, allowed: &[&str]) -> AppResult<()> {
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) if allowed.iter().any(|a| ext.eq_ignore_ascii_case(a)) => Ok(()),
        _ => Err(AppError::InvalidInput(format!("export files must use the .{} extension", allowed[0]))),
    }
}

/// Write `snap` to `path` in `format`. CSV writes the entities there and the links next to it
/// (`<name>-links.csv`). Returns every file written.
pub fn export(path: &Path, format: ExportFormat, snap: &CaseSnapshot) -> AppResult<Vec<PathBuf>> {
    check_extension(path, format.extensions())?;
    let now = chrono::Utc::now();
    match format {
        ExportFormat::Json => {
            write(path, &to_json(snap)?)?;
            Ok(vec![path.to_owned()])
        }
        ExportFormat::Graphml => {
            write(path, &to_graphml(snap))?;
            Ok(vec![path.to_owned()])
        }
        ExportFormat::Markdown => {
            write(path, &to_markdown(snap, now))?;
            Ok(vec![path.to_owned()])
        }
        ExportFormat::Csv => {
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("export");
            let links = path.with_file_name(format!("{stem}-links.csv"));
            let (entities_csv, links_csv) = to_csv(snap);
            write(path, &entities_csv)?;
            write(&links, &links_csv)?;
            Ok(vec![path.to_owned(), links])
        }
    }
}

/// Decode a base64 PNG from the canvas and write it to `path` (must end in `.png`).
pub fn write_png(path: &Path, base64_png: &str) -> AppResult<()> {
    use base64::Engine as _;
    check_extension(path, &["png"])?;
    let data = base64_png.split_once(',').map_or(base64_png, |(head, rest)| if head.starts_with("data:") { rest } else { base64_png });
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .map_err(|e| AppError::InvalidInput(format!("image data is not valid base64: {e}")))?;
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(AppError::InvalidInput("image data is not a PNG".into()));
    }
    write_bytes(path, &bytes)
}

fn write(path: &Path, text: &str) -> AppResult<()> {
    write_bytes(path, text.as_bytes())
}

/// Write via a temporary file in the same folder, then rename, so a failed export never leaves half a file.
fn write_bytes(path: &Path, bytes: &[u8]) -> AppResult<()> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("export");
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", Uuid::new_v4().simple()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    Ok(())
}

// --- JSON ---------------------------------------------------------------------------

/// The case snapshot (loadable in the browser preview) without the AI conversation.
pub fn to_json(snap: &CaseSnapshot) -> AppResult<String> {
    let mut out = snap.clone();
    out.chat.clear();
    out.skipped_entities = 0;
    Ok(serde_json::to_string_pretty(&out)?)
}

// --- GraphML ------------------------------------------------------------------------

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // XML 1.0 forbids most control characters, even escaped.
            '\t' | '\n' | '\r' => out.push(c),
            c if (c as u32) < 0x20 => out.push('\u{FFFD}'),
            c => out.push(c),
        }
    }
    out
}

/// GraphML with `label`, `type`, `value`, `notes`, `tags`, `properties` (JSON) and canvas `x`/`y` on nodes,
/// and `label`, `transform_source`, `timestamp` on edges.
pub fn to_graphml(snap: &CaseSnapshot) -> String {
    let mut s = String::new();
    s.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    s.push_str("<graphml xmlns=\"http://graphml.graphdrawing.org/xmlns\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:schemaLocation=\"http://graphml.graphdrawing.org/xmlns http://graphml.graphdrawing.org/xmlns/1.0/graphml.xsd\">\n");
    for (id, attr, ty) in [
        ("n_label", "label", "string"),
        ("n_type", "type", "string"),
        ("n_value", "value", "string"),
        ("n_notes", "notes", "string"),
        ("n_tags", "tags", "string"),
        ("n_properties", "properties", "string"),
        ("n_created_at", "created_at", "string"),
        ("n_x", "x", "double"),
        ("n_y", "y", "double"),
    ] {
        let _ = writeln!(s, "  <key id=\"{id}\" for=\"node\" attr.name=\"{attr}\" attr.type=\"{ty}\"/>");
    }
    for (id, attr) in [("e_label", "label"), ("e_transform_source", "transform_source"), ("e_timestamp", "timestamp")] {
        let _ = writeln!(s, "  <key id=\"{id}\" for=\"edge\" attr.name=\"{attr}\" attr.type=\"string\"/>");
    }
    let _ = writeln!(s, "  <graph id=\"{}\" edgedefault=\"directed\">", xml_escape(&snap.name));
    for e in &snap.entities {
        let _ = writeln!(s, "    <node id=\"{}\">", e.id);
        let mut data = |key: &str, val: &str| {
            let _ = writeln!(s, "      <data key=\"{key}\">{}</data>", xml_escape(val));
        };
        data("n_label", &e.value);
        data("n_type", e.entity_type.as_str());
        data("n_value", &e.value);
        if !e.notes.is_empty() {
            data("n_notes", &e.notes);
        }
        if !e.tags.is_empty() {
            data("n_tags", &e.tags.join(", "));
        }
        if !e.properties.is_empty() {
            data("n_properties", &Value::Object(e.properties.clone()).to_string());
        }
        data("n_created_at", &e.created_at.to_rfc3339());
        if let Some(p) = snap.positions.get(&e.id) {
            data("n_x", &p.x.to_string());
            data("n_y", &p.y.to_string());
        }
        s.push_str("    </node>\n");
    }
    for e in &snap.edges {
        let _ = writeln!(s, "    <edge id=\"{}\" source=\"{}\" target=\"{}\">", e.id, e.source_id, e.target_id);
        let _ = writeln!(s, "      <data key=\"e_label\">{}</data>", xml_escape(&e.label));
        let _ = writeln!(s, "      <data key=\"e_transform_source\">{}</data>", xml_escape(&e.transform_source));
        let _ = writeln!(s, "      <data key=\"e_timestamp\">{}</data>", e.timestamp.to_rfc3339());
        s.push_str("    </edge>\n");
    }
    s.push_str("  </graph>\n</graphml>\n");
    s
}

// --- CSV ----------------------------------------------------------------------------

fn csv_field(s: &str) -> String {
    // Leading = + - @ make spreadsheets evaluate the cell as a formula (CSV injection): prefix a quote.
    let guarded = if s.starts_with(['=', '+', '-', '@', '\t', '\r']) { format!("'{s}") } else { s.to_owned() };
    if guarded.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", guarded.replace('"', "\"\""))
    } else {
        guarded
    }
}

fn csv_row(fields: &[&str]) -> String {
    let mut row = fields.iter().map(|f| csv_field(f)).collect::<Vec<_>>().join(",");
    row.push_str("\r\n");
    row
}

/// (entities.csv, links.csv). Links carry the type and value of both ends so they read on their own.
pub fn to_csv(snap: &CaseSnapshot) -> (String, String) {
    let mut entities = csv_row(&["id", "type", "value", "tags", "notes", "properties", "created_at"]);
    for e in &snap.entities {
        let props = if e.properties.is_empty() { String::new() } else { Value::Object(e.properties.clone()).to_string() };
        entities.push_str(&csv_row(&[
            &e.id.to_string(),
            e.entity_type.as_str(),
            &e.value,
            &e.tags.join("; "),
            &e.notes,
            &props,
            &e.created_at.to_rfc3339(),
        ]));
    }
    let by_id: HashMap<Uuid, &Entity> = snap.entities.iter().map(|e| (e.id, e)).collect();
    let end = |id: &Uuid| by_id.get(id).map_or(("", ""), |e| (e.entity_type.as_str(), e.value.as_str()));
    let mut links = csv_row(&[
        "id",
        "source_type",
        "source_value",
        "label",
        "target_type",
        "target_value",
        "transform_source",
        "timestamp",
        "source_id",
        "target_id",
    ]);
    for e in &snap.edges {
        let (st, sv) = end(&e.source_id);
        let (tt, tv) = end(&e.target_id);
        links.push_str(&csv_row(&[
            &e.id.to_string(),
            st,
            sv,
            &e.label,
            tt,
            tv,
            &e.transform_source,
            &e.timestamp.to_rfc3339(),
            &e.source_id.to_string(),
            &e.target_id.to_string(),
        ]));
    }
    (entities, links)
}

// --- Markdown -----------------------------------------------------------------------

/// Inline code span that survives backticks inside the value.
fn code(s: &str) -> String {
    let one_line = s.replace(['\r', '\n'], " ");
    let longest = one_line.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    let pad = if one_line.starts_with('`') || one_line.ends_with('`') { " " } else { "" };
    format!("{fence}{pad}{one_line}{pad}{fence}")
}

/// Escape text for a Markdown table cell or list item.
fn md_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.replace(['\r', '\n'], " ").chars() {
        if "\\`*_[]<>|#".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn prop_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(items) if items.iter().all(|i| !i.is_object() && !i.is_array()) => {
            items.iter().map(prop_value).collect::<Vec<_>>().join(", ")
        }
        other => other.to_string(),
    }
}

fn humanize(label: &str) -> String {
    label.replace('_', " ")
}

/// A human-readable case report: summary, then every entity grouped by type with its properties,
/// notes and links (and the lookup that found each link).
pub fn to_markdown(snap: &CaseSnapshot, generated: chrono::DateTime<chrono::Utc>) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "# {}\n", md_text(&snap.name));
    let _ = writeln!(
        s,
        "Report generated by libreOSINT {} on {} · {} entities · {} links\n",
        env!("CARGO_PKG_VERSION"),
        generated.format("%Y-%m-%d %H:%M UTC"),
        snap.entities.len(),
        snap.edges.len()
    );

    let mut by_type: BTreeMap<usize, Vec<&Entity>> = BTreeMap::new();
    for e in &snap.entities {
        let order = EntityType::ALL.iter().position(|t| *t == e.entity_type).unwrap_or(usize::MAX);
        by_type.entry(order).or_default().push(e);
    }
    for list in by_type.values_mut() {
        list.sort_by_cached_key(|e| e.value.to_lowercase());
    }

    if !by_type.is_empty() {
        s.push_str("## Summary\n\n| Type | Count |\n| --- | ---: |\n");
        for list in by_type.values() {
            let _ = writeln!(s, "| {} | {} |", list[0].entity_type.as_str().replace('_', " "), list.len());
        }
        s.push('\n');
    }

    let by_id: HashMap<Uuid, &Entity> = snap.entities.iter().map(|e| (e.id, e)).collect();
    let mut outgoing: HashMap<Uuid, Vec<&Edge>> = HashMap::new();
    let mut incoming: HashMap<Uuid, Vec<&Edge>> = HashMap::new();
    for e in &snap.edges {
        outgoing.entry(e.source_id).or_default().push(e);
        incoming.entry(e.target_id).or_default().push(e);
    }
    let describe = |id: &Uuid| {
        by_id
            .get(id)
            .map_or_else(|| "(missing)".to_string(), |e| format!("{} ({})", code(&e.value), e.entity_type.as_str().replace('_', " ")))
    };
    let via = |e: &Edge| {
        let src = if e.transform_source == "manual" { "added by hand".to_string() } else { format!("via {}", code(&e.transform_source)) };
        format!("{src}, {}", e.timestamp.format("%Y-%m-%d"))
    };

    for list in by_type.values() {
        let _ = writeln!(s, "## {} ({})\n", list[0].entity_type.as_str().replace('_', " "), list.len());
        for e in list {
            let _ = writeln!(s, "### {}\n", code(&e.value));
            if !e.tags.is_empty() {
                let tags = e.tags.iter().map(|t| code(t)).collect::<Vec<_>>().join(" ");
                let _ = writeln!(s, "Tags: {tags}\n");
            }
            if !e.notes.trim().is_empty() {
                for line in e.notes.trim().lines() {
                    let _ = writeln!(s, "> {line}");
                }
                s.push('\n');
            }
            if !e.properties.is_empty() {
                s.push_str("| Property | Value |\n| --- | --- |\n");
                for (k, v) in &e.properties {
                    let _ = writeln!(s, "| {} | {} |", md_text(k), md_text(&prop_value(v)));
                }
                s.push('\n');
            }
            let out = outgoing.get(&e.id).map(Vec::as_slice).unwrap_or_default();
            let inc = incoming.get(&e.id).map(Vec::as_slice).unwrap_or_default();
            if !out.is_empty() || !inc.is_empty() {
                s.push_str("Links:\n\n");
                for l in out {
                    let _ = writeln!(s, "- {} → {} ({})", humanize(&l.label), describe(&l.target_id), via(l));
                }
                for l in inc {
                    let _ = writeln!(s, "- ← {} {} ({})", humanize(&l.label), describe(&l.source_id), via(l));
                }
                s.push('\n');
            }
            let _ = writeln!(s, "<sub>First seen {}</sub>\n", e.created_at.format("%Y-%m-%d %H:%M UTC"));
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Position;
    use serde_json::json;

    fn sample() -> CaseSnapshot {
        let mut domain = Entity::new(EntityType::Domain, "example.com");
        domain.tags = vec!["target".into()];
        domain.notes = "Main site\nseen in <phishing> mail".into();
        domain.properties.insert("registrar".into(), json!("Example | Registrar"));
        let mut ip = Entity::new(EntityType::IPv4, "192.0.2.1");
        ip.properties.insert("ports".into(), json!([80, 443]));
        let mut formula = Entity::new(EntityType::Person, "=HYPERLINK(\"x\")");
        formula.notes = "a, \"quoted\" note".into();
        let edge = Edge::new(domain.id, ip.id, "resolves_to", "domain_to_dns");
        let mut positions = HashMap::new();
        positions.insert(domain.id, Position { x: 1.5, y: -2.0 });
        CaseSnapshot {
            format: "libre-osint-case".into(),
            version: 1,
            name: "Case <A&B>".into(),
            entities: vec![domain, ip, formula],
            edges: vec![edge],
            positions,
            chat: vec![crate::storage::ChatMessage {
                id: "m1".into(),
                role: "user".into(),
                content: "secret question".into(),
                meta: Value::Null,
                created_at: chrono::Utc::now(),
            }],
            skipped_entities: 0,
        }
    }

    #[test]
    fn json_drops_the_chat_and_round_trips() {
        let text = to_json(&sample()).unwrap();
        assert!(!text.contains("secret question"));
        let back: CaseSnapshot = serde_json::from_str(&text).unwrap();
        assert_eq!(back.entities.len(), 3);
        assert_eq!(back.edges.len(), 1);
    }

    #[test]
    fn graphml_escapes_and_includes_positions() {
        let g = to_graphml(&sample());
        assert!(g.contains("<graph id=\"Case &lt;A&amp;B&gt;\""));
        assert!(g.contains("&lt;phishing&gt;"));
        assert!(g.contains("<data key=\"n_x\">1.5</data>"));
        assert!(g.contains("<data key=\"e_label\">resolves_to</data>"));
        assert_eq!(g.matches("<node ").count(), 3);
        assert!(xml_escape("a\u{1}b").contains('\u{FFFD}'));
    }

    #[test]
    fn csv_quotes_and_guards_formulas() {
        let (entities, links) = to_csv(&sample());
        assert!(entities.contains("\"'=HYPERLINK(\"\"x\"\")\""), "{entities}");
        assert!(entities.contains("\"a, \"\"quoted\"\" note\""));
        assert!(links.contains(",Domain,example.com,resolves_to,IPv4,192.0.2.1,domain_to_dns,"));
        assert_eq!(entities.matches("\r\n").count(), 4, "header + 3 rows; the multi-line note stays inside its quoted field");
    }

    #[test]
    fn markdown_report_lists_entities_and_links() {
        let md = to_markdown(&sample(), chrono::Utc::now());
        assert!(md.starts_with("# Case \\<A&B\\>\n"));
        assert!(md.contains("| Domain | 1 |"));
        assert!(md.contains("### `example.com`"));
        assert!(md.contains("- resolves to → `192.0.2.1` (IPv4) (via `domain_to_dns`"));
        assert!(md.contains("- ← resolves to `example.com` (Domain)"));
        assert!(md.contains("| registrar | Example \\| Registrar |"));
        assert!(md.contains("| ports | 80, 443 |"));
        assert!(md.contains("> seen in <phishing> mail"));
        assert!(!md.contains("secret question"));
    }

    #[test]
    fn code_spans_survive_backticks() {
        assert_eq!(code("a`b"), "``a`b``");
        assert_eq!(code("`x"), "`` `x ``");
    }

    #[test]
    fn export_checks_extensions_and_writes_files() {
        let dir = tempfile::tempdir().unwrap();
        let snap = sample();
        assert!(export(&dir.path().join("x.txt"), ExportFormat::Json, &snap).is_err());
        let written = export(&dir.path().join("case.csv"), ExportFormat::Csv, &snap).unwrap();
        assert_eq!(written, vec![dir.path().join("case.csv"), dir.path().join("case-links.csv")]);
        assert!(std::fs::read_to_string(&written[1]).unwrap().contains("resolves_to"));
        export(&dir.path().join("r.MD"), ExportFormat::Markdown, &snap).unwrap();
        export(&dir.path().join("g.graphml"), ExportFormat::Graphml, &snap).unwrap();
        // No temporary files left behind.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 4);
    }

    #[test]
    fn png_must_be_a_png() {
        use base64::Engine as _;
        let dir = tempfile::tempdir().unwrap();
        let png = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nrest");
        write_png(&dir.path().join("a.png"), &format!("data:image/png;base64,{png}")).unwrap();
        write_png(&dir.path().join("b.png"), &png).unwrap();
        assert!(write_png(&dir.path().join("c.png"), "bm90IGEgcG5n").is_err());
        assert!(write_png(&dir.path().join("d.jpg"), &png).is_err());
    }
}
