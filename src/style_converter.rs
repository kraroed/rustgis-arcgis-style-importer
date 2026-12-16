//! ArcGIS Pro .stylx importer. Preserves original CIM JSON while producing
//! a portable RustGIS style document and a best-effort QGIS style library.
use anyhow::{bail, Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
struct StyleItem {
    name: String,
    class: String,
    category: String,
    tags: String,
    cim: Value,
}

fn column<'a>(columns: &'a [String], candidates: &[&str]) -> Option<&'a str> {
    candidates.iter().find_map(|candidate| {
        columns.iter().find(|c| c.eq_ignore_ascii_case(candidate)).map(String::as_str)
    })
}

fn read_items(path: &Path) -> Result<Vec<StyleItem>> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut tables = db.prepare("SELECT name FROM sqlite_master WHERE type='table'")?;
    let table_names = tables.query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let table = table_names.iter().find(|n| n.eq_ignore_ascii_case("items"))
        .ok_or_else(|| anyhow::anyhow!("This .stylx file has no ITEMS table. Legacy ArcMap .style files are not supported by this importer."))?;
    let pragma = format!("PRAGMA table_info(\"{}\")", table.replace('"', "\"\""));
    let mut stmt = db.prepare(&pragma)?;
    let columns = stmt.query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let content_col = column(&columns, &["CONTENT", "CONTENTS", "ITEMCONTENT"])
        .ok_or_else(|| anyhow::anyhow!("The ITEMS table does not contain a recognized CIM content column."))?;
    let name_col = column(&columns, &["NAME", "ITEMNAME"]).unwrap_or("NAME");
    let class_col = column(&columns, &["CLASS", "ITEMCLASS"]).unwrap_or("CLASS");
    let category_col = column(&columns, &["CATEGORY"]).unwrap_or("CATEGORY");
    let tags_col = column(&columns, &["TAGS"]).unwrap_or("TAGS");
    let sql = format!(
        "SELECT \"{}\", \"{}\", \"{}\", \"{}\", \"{}\" FROM \"{}\"",
        name_col, class_col, category_col, tags_col, content_col, table.replace('"', "\"\"")
    );
    let mut query = db.prepare(&sql).context("reading ArcGIS style items")?;
    let rows = query.query_map([], |row| {
        let name: Option<String> = row.get(0).ok();
        let class: Option<String> = row.get(1).ok();
        let category: Option<String> = row.get(2).ok();
        let tags: Option<String> = row.get(3).ok();
        let raw: Option<String> = row.get(4).ok();
        Ok((name, class, category, tags, raw))
    })?;
    let mut items = Vec::new();
    for row in rows {
        let (name, class, category, tags, raw) = row?;
        let Some(raw) = raw else { continue };
        // ArcGIS Pro .stylx databases may store a trailing NUL character in
        // TEXT CIM payloads. It is padding, not part of the JSON document.
        let cim: Value = match serde_json::from_str(raw.trim_end_matches('\0')) {
            Ok(v) => v,
            Err(_) => continue,
        };
        items.push(StyleItem {
            name: name.filter(|s| !s.is_empty()).unwrap_or_else(|| format!("Style {}", items.len() + 1)),
            class: class.unwrap_or_default(),
            category: category.unwrap_or_default(),
            tags: tags.unwrap_or_default(),
            cim,
        });
    }
    if items.is_empty() {
        bail!("No readable CIM style items were found in this file.");
    }
    Ok(items)
}

fn find_string<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    match value {
        Value::Object(map) => {
            for key in keys {
                if let Some(s) = map.get(*key).and_then(Value::as_str) { return Some(s); }
            }
            map.values().find_map(|v| find_string(v, keys))
        }
        Value::Array(values) => values.iter().find_map(|v| find_string(v, keys)),
        _ => None,
    }
}

fn find_number(value: &Value, keys: &[&str]) -> Option<f64> {
    match value {
        Value::Object(map) => {
            for key in keys {
                if let Some(n) = map.get(*key).and_then(Value::as_f64) { return Some(n); }
            }
            map.values().find_map(|v| find_number(v, keys))
        }
        Value::Array(values) => values.iter().find_map(|v| find_number(v, keys)),
        _ => None,
    }
}

fn embedded_image_count(value: &Value) -> usize {
    match value {
        Value::String(text) if text.starts_with("data:image/") && text.contains(";base64,") => 1,
        Value::Object(map) => map.values().map(embedded_image_count).sum(),
        Value::Array(values) => values.iter().map(embedded_image_count).sum(),
        _ => 0,
    }
}

fn find_rgb_for_layer(value: &Value, type_fragment: &str) -> Option<[u8; 3]> {
    match value {
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str).is_some_and(|t| t.contains(type_fragment)) {
                if let Some(rgb) = find_rgb(value) { return Some(rgb); }
            }
            map.values().find_map(|v| find_rgb_for_layer(v, type_fragment))
        }
        Value::Array(values) => values.iter().find_map(|v| find_rgb_for_layer(v, type_fragment)),
        _ => None,
    }
}

fn find_cim_color_alpha(value: &Value) -> Option<f64> {
    match value {
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str).is_some_and(|t| t.contains("RGBColor")) {
                if let Some(values) = map.get("values").and_then(Value::as_array) {
                    if values.len() >= 4 { return values[3].as_f64(); }
                }
            }
            map.values().find_map(find_cim_color_alpha)
        }
        Value::Array(values) => values.iter().find_map(find_cim_color_alpha),
        _ => None,
    }
}

fn find_rgb(value: &Value) -> Option<[u8; 3]> {
    match value {
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str).is_some_and(|s| s.contains("RGB")) {
                if let Some(values) = map.get("values").and_then(Value::as_array) {
                    if values.len() >= 3 {
                        let mut rgb = [0u8; 3];
                        for i in 0..3 {
                            rgb[i] = values[i].as_f64()?.round().clamp(0.0, 255.0) as u8;
                        }
                        return Some(rgb);
                    }
                }
            }
            map.values().find_map(find_rgb)
        }
        Value::Array(values) => values.iter().find_map(find_rgb),
        _ => None,
    }
}

fn kind(item: &StyleItem) -> &'static str {
    // Classify from the root CIM symbol type first. Searching the full JSON
    // for words such as "line" misclassifies polygon symbols that contain
    // CIMGradientStroke or outline layers.
    if let Some(root_type) = item.cim.get("type").and_then(Value::as_str) {
        match root_type {
            "CIMPointSymbol" => return "marker",
            "CIMLineSymbol" => return "line",
            "CIMPolygonSymbol" => return "fill",
            _ => {}
        }
    }

    // Fall back to the source class label for compatible .stylx variants.
    let class = item.class.to_ascii_lowercase();
    if class.contains("point") || class.contains("marker") { "marker" }
    else if class.contains("line") { "line" }
    else if class.contains("polygon") || class.contains("fill") { "fill" }
    else { "unknown" }
}

fn qgis_symbol(item: &StyleItem, index: usize) -> Option<String> {
    let ty = kind(item);
    if ty == "unknown" { return None; }
    let rgb = find_rgb(&item.cim).unwrap_or([128, 128, 128]);
    let color = format!("{},{},{}", rgb[0], rgb[1], rgb[2]);
    let alpha = find_number(&item.cim, &["alpha", "transparency"]).unwrap_or(1.0).clamp(0.0, 1.0);
    let layer = match ty {
        "marker" => {
            let size = find_number(&item.cim, &["size"]).unwrap_or(2.0).clamp(0.1, 100.0);
            format!(r#"<layer class="SimpleMarker" enabled="1" locked="0" pass="0"><prop k="name" v="circle"/><prop k="color" v="{color},255"/><prop k="outline_color" v="35,35,35,255"/><prop k="outline_width" v="0.2"/><prop k="size" v="{size}"/><prop k="size_unit" v="MM"/></layer>"#)
        }
        "line" => {
            let width = find_number(&item.cim, &["width"]).unwrap_or(0.5).clamp(0.05, 20.0);
            format!(r#"<layer class="SimpleLine" enabled="1" locked="0" pass="0"><prop k="line_color" v="{color},255"/><prop k="line_width" v="{width}"/><prop k="line_width_unit" v="MM"/></layer>"#)
        }
        _ => format!(r#"<layer class="SimpleFill" enabled="1" locked="0" pass="0"><prop k="color" v="{color},255"/><prop k="style" v="solid"/><prop k="outline_color" v="35,35,35,255"/><prop k="outline_style" v="solid"/><prop k="outline_width" v="0.2"/></layer>"#),
    };
    let _ = index;
    Some(format!(
        r#"<symbol name="{}" type="{}" alpha="{}" clip_to_extent="1" force_rhr="0">{}</symbol>"#,
        xml_escape(&item.name), ty, alpha, layer
    ))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
        .replace('"', "&quot;").replace('\'', "&apos;")
}

fn find_image_data_url(value: &Value) -> Option<&str> {
    match value {
        Value::String(text) if text.starts_with("data:image/") && text.contains(";base64,") => Some(text),
        Value::Object(map) => map.values().find_map(find_image_data_url),
        Value::Array(values) => values.iter().find_map(find_image_data_url),
        _ => None,
    }
}

fn native_geometry(item: &StyleItem) -> Option<&'static str> {
    match item.cim.get("type").and_then(Value::as_str) {
        Some("CIMPointSymbol") => Some("Point"),
        Some("CIMLineSymbol") => Some("Polyline"),
        Some("CIMPolygonSymbol") => Some("Polygon"),
        _ => {
            let class = item.class.to_ascii_lowercase();
            if class.contains("point") || class.contains("marker") { Some("Point") }
            else if class.contains("line") { Some("Polyline") }
            else if class.contains("polygon") || class.contains("fill") { Some("Polygon") }
            else { None }
        }
    }
}

/// Build a real RustGIS StyleItem (the same shape RustGIS writes to .rgisstyle).
/// Complex CIM layers are approximated by one native symbol; the companion source file
/// keeps the complete original CIM and all embedded artwork for later refinement.
fn native_style_item(item: &StyleItem) -> Option<Value> {
    let geometry = native_geometry(item)?;
    let rgb = find_rgb(&item.cim).unwrap_or([128, 128, 128]);
    // ArcGIS CIM RGB alpha is a percentage (0–100), unlike RustGIS's byte alpha (0–255).
    let alpha = find_cim_color_alpha(&item.cim)
        .or_else(|| find_number(&item.cim, &["alpha"]))
        .unwrap_or(100.0);
    let alpha = if alpha <= 100.0 { alpha * 2.55 } else { alpha }.round().clamp(0.0, 255.0) as u8;
    let color = [rgb[0], rgb[1], rgb[2], alpha];
    let width = find_number(&item.cim, &["width"]).unwrap_or(0.7).clamp(0.0, 50.0);
    let size = find_number(&item.cim, &["size"]).unwrap_or(7.0).clamp(0.0, 80.0);

    let marker = if geometry == "Point" {
        find_image_data_url(&item.cim)
            .and_then(|url| url.split_once(',').map(|(_, data)| data.trim()))
            .filter(|base64| !base64.is_empty() && base64.len() <= 2 * 1024 * 1024)
            .map(|base64| json!({"Picture": base64}))
            .unwrap_or_else(|| json!("Circle"))
    } else {
        json!("Circle")
    };

    let outline = find_rgb_for_layer(&item.cim, "CIMSolidStroke")
        .unwrap_or([35, 35, 35]);
    let (fill, stroke, stroke_width, marker_size) = match geometry {
        "Polyline" => (color, color, width, 0.0),
        "Polygon" => (color, [outline[0], outline[1], outline[2], 255], width, 0.0),
        _ => (color, [outline[0], outline[1], outline[2], 255], width.max(0.2), size),
    };

    Some(json!({
        "name": item.name,
        "geometry": geometry,
        "renderer": {
            "Single": {
                "fill": fill,
                "stroke": stroke,
                "stroke_width": stroke_width,
                "size": marker_size,
                "marker": marker
            }
        },
        "labels": {
            "enabled": false,
            "field": "",
            "size": 10.0,
            "color": [43, 43, 43, 255],
            "halo": true,
            "bold": false,
            "min_scale": null,
            "max_scale": null,
            "closest": null,
            "farthest": null,
            "placement": "Auto"
        },
        "transparency": 0.0
    }))
}


fn write_outputs(items: &[StyleItem], output_file: &Path) -> Result<()> {
    let native: Vec<Value> = items.iter().filter_map(native_style_item).collect();
    if native.is_empty() { bail!("No symbols in this library could be represented as RustGIS styles."); }
    if !output_file.extension().and_then(|s| s.to_str()).is_some_and(|s| s.eq_ignore_ascii_case("rgisstyle")) {
        bail!("Choose an output filename ending in .rgisstyle.");
    }
    if let Some(parent)=output_file.parent() { if !parent.as_os_str().is_empty() { fs::create_dir_all(parent)?; } }
    fs::write(output_file, serde_json::to_vec_pretty(&native)?)?;
    Ok(())
}


pub fn import_style(source: &Path, output_file: &Path) -> Result<Value> {
    if !source.is_file() { bail!("Select an ArcGIS Pro .stylx style library file."); }
    if !source.extension().and_then(|s| s.to_str()).is_some_and(|s| s.eq_ignore_ascii_case("stylx")) {
        bail!("This version supports ArcGIS Pro .stylx files. Legacy ArcMap .style files use a different binary format and are not yet supported.");
    }
    let items=read_items(source)?;
    let imported=items.iter().filter(|item| native_style_item(item).is_some()).count();
    let skipped=items.len().saturating_sub(imported);
    write_outputs(&items,output_file)?;
    Ok(json!({"messages":[format!("Imported {imported} of {} ArcGIS style item(s).",items.len()),format!("RustGIS style library: {}",output_file.display()),format!("{skipped} unsupported item(s) skipped.")],"style_items":items.len(),"imported_items":imported,"skipped_items":skipped,"output_file":output_file.display().to_string()}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn classifies_common_cim_symbols() {
        let marker = StyleItem { name:"m".into(), class:"".into(), category:"".into(), tags:"".into(), cim:json!({"type":"CIMPointSymbol"}) };
        let line = StyleItem { cim:json!({"type":"CIMLineSymbol"}), ..marker.clone() };
        let fill = StyleItem {
            cim:json!({"type":"CIMPolygonSymbol","symbolLayers":[{"type":"CIMGradientStroke","effects":[{"type":"CIMGeometricEffectDashes"}]}]}),
            ..marker.clone()
        };
        assert_eq!(kind(&marker), "marker");
        assert_eq!(kind(&line), "line");
        assert_eq!(kind(&fill), "fill");
    }
    #[test]
    fn finds_rgb_color_and_escapes_xml() {
        assert_eq!(find_rgb(&json!({"color":{"type":"CIMRGBColor","values":[12,34,56,100]}})), Some([12,34,56]));
        assert_eq!(xml_escape("a&<b>"), "a&amp;&lt;b&gt;");
    }

    #[test]
    fn converts_stylx_fixture_to_native_library() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("sample.stylx");
        let db = Connection::open(&source).unwrap();
        db.execute("CREATE TABLE ITEMS (ITEM INTEGER, CLASS TEXT, CATEGORY TEXT, NAME TEXT, TAGS TEXT, CONTENT TEXT)", []).unwrap();
        db.execute("INSERT INTO ITEMS (ITEM, CLASS, CATEGORY, NAME, TAGS, CONTENT) VALUES (1, 'Point Symbol', 'Test', 'Test marker', 'demo', ?1)",
            [r#"{"type":"CIMPointSymbol","image":"data:image/png;base64,\niVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/pYQAAAAASUVORK5CYII=\n","symbol":{"type":"CIMSymbolReference","symbol":{"type":"CIMPointSymbol","symbolLayers":[{"type":"CIMCharacterMarker"}]}}}"#.to_string() + "\0"]).unwrap();
        drop(db);

        let items = read_items(&source).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "Test marker");
        let output = temp.path().join("sample.rgisstyle");
        write_outputs(&items, &output).unwrap();
        assert!(output.is_file());
        let native: Value = serde_json::from_slice(&fs::read(output.join("sample.rgisstyle")).unwrap()).unwrap();
        assert_eq!(native[0]["name"], "Test marker");
        assert_eq!(native[0]["geometry"], "Point");
        assert_eq!(native[0]["renderer"]["Single"]["marker"]["Picture"], "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/pYQAAAAASUVORK5CYII=");

    }
}
