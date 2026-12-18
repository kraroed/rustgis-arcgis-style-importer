//! ArcGIS Pro .stylx importer. Preserves original CIM JSON while producing
//! Imports ArcGIS Pro CIM symbols into native RustGIS style items.
use anyhow::{bail, Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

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
    // In ArcGIS Pro styles, ITEMS.CLASS is normally an integer foreign key into CLASSES.
    // Some variants store the class name directly, so both forms are accepted.
    let class_names: HashMap<i64, String> = if let Some(classes_table)=table_names.iter().find(|n| n.eq_ignore_ascii_case("classes")) {
        let sql=format!("SELECT ID, NAME FROM \"{}\"",classes_table.replace('"',"\"\""));
        let mut query=db.prepare(&sql)?;
        let rows=query.query_map([],|row| Ok((row.get::<_,i64>(0)?,row.get::<_,String>(1)?)))?;
        rows.collect::<rusqlite::Result<HashMap<_,_>>>()?
    } else {
        HashMap::new()
    };
    let name_col = column(&columns, &["NAME", "ITEMNAME"]).unwrap_or("NAME");
    let class_col = column(&columns, &["CLASS", "ITEMCLASS"]).unwrap_or("CLASS");
    let category_col = column(&columns, &["CATEGORY"]).unwrap_or("CATEGORY");
    let tags_col = column(&columns, &["TAGS"]).unwrap_or("TAGS");
    let order_by = column(&columns, &["ID"])
        .map(|col| format!(" ORDER BY \"{col}\""))
        .unwrap_or_else(|| " ORDER BY rowid".to_string());
    let sql = format!(
        "SELECT \"{}\", \"{}\", \"{}\", \"{}\", \"{}\" FROM \"{}\"{}",
        name_col, class_col, category_col, tags_col, content_col, table.replace('"', "\"\""), order_by
    );
    let mut query = db.prepare(&sql).context("reading ArcGIS style items")?;
    let rows = query.query_map([], |row| {
        let name: Option<String> = row.get(0).ok();
        let class_value: rusqlite::types::Value = row.get(1)?;
        let class: Option<String> = match class_value {
            rusqlite::types::Value::Integer(id) => class_names.get(&id).cloned(),
            rusqlite::types::Value::Text(name) => Some(name),
            _ => None,
        };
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

fn find_image_data_url(value: &Value) -> Option<&str> {
    match value {
        Value::String(text) if text.starts_with("data:image/") && text.contains(";base64,") => Some(text),
        Value::Object(map) => map.values().find_map(find_image_data_url),
        Value::Array(values) => values.iter().find_map(find_image_data_url),
        _ => None,
    }
}

/// Extract a data URL's base64 payload. ArcGIS Pro wraps long CIM image payloads
/// across lines; RustGIS expects compact base64, so remove all ASCII whitespace.
fn image_base64(url: &str) -> Option<String> {
    let (_, data) = url.split_once(',')?;
    let base64: String = data.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if base64.is_empty() || base64.len() > 2 * 1024 * 1024 { return None; }
    Some(base64)
}

/// Find the CIM picture-marker layer so its tintColor can be applied to the
/// embedded image. Watercolor's marker PNGs are white alpha masks; retaining
/// the PNG without this tint leaves the marker shape visible but uncolored.
fn find_picture_marker_layer(value: &Value) -> Option<&Value> {
    match value {
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some("CIMPictureMarker")
                && map.get("url").and_then(Value::as_str).is_some_and(|s| s.starts_with("data:image/")) {
                return Some(value);
            }
            map.values().find_map(find_picture_marker_layer)
        }
        Value::Array(values) => values.iter().find_map(find_picture_marker_layer),
        _ => None,
    }
}

/// Bake CIMPictureMarker.tintColor into a white/greyscale PNG alpha mask.
/// RustGIS's Picture marker renderer draws the image as supplied and does not
/// apply ArcGIS CIM tintColor at render time.
fn tinted_picture_base64(layer: &Value) -> Option<String> {
    use base64::Engine;
    use image::ImageFormat;
    use std::io::Cursor;

    let url = layer.get("url")?.as_str()?;
    let encoded = image_base64(url)?;
    let bytes = base64::engine::general_purpose::STANDARD.decode(encoded).ok()?;
    let tint = layer.pointer("/tintColor/values")?.as_array()?;
    if tint.len() < 4 { return None; }
    let red = tint[0].as_f64()?.round().clamp(0.0, 255.0) as u8;
    let green = tint[1].as_f64()?.round().clamp(0.0, 255.0) as u8;
    let blue = tint[2].as_f64()?.round().clamp(0.0, 255.0) as u8;
    let alpha = (tint[3].as_f64()?.clamp(0.0, 100.0) * 2.55).round() as u8;

    let mut image = image::load_from_memory(&bytes).ok()?.to_rgba8();
    for pixel in image.pixels_mut() {
        pixel.0[0] = ((pixel.0[0] as u16 * red as u16) / 255) as u8;
        pixel.0[1] = ((pixel.0[1] as u16 * green as u16) / 255) as u8;
        pixel.0[2] = ((pixel.0[2] as u16 * blue as u16) / 255) as u8;
        pixel.0[3] = ((pixel.0[3] as u16 * alpha as u16) / 255) as u8;
    }

    let mut output = Cursor::new(Vec::new());
    image.write_to(&mut output, ImageFormat::Png).ok()?;
    Some(base64::engine::general_purpose::STANDARD.encode(output.into_inner()))
}

/// Collect every symbol layer of a CIM type, in its symbol-layer order.
fn find_cim_layers<'a>(value: &'a Value, wanted: &str, found: &mut Vec<&'a Value>) {
    match value {
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some(wanted) {
                found.push(value);
            }
            for child in map.values() {
                find_cim_layers(child, wanted, found);
            }
        }
        Value::Array(values) => {
            for child in values {
                find_cim_layers(child, wanted, found);
            }
        }
        _ => {}
    }
}

/// Read an embedded picture layer and apply its CIM tint when one is supplied.
fn picture_layer_base64(layer: &Value) -> Option<String> {
    tinted_picture_base64(layer).or_else(|| layer.get("url").and_then(Value::as_str).and_then(image_base64))
}

/// Represent CIM picture fills with RustGIS's repeated picture-marker dot fill.
/// This is a deliberate approximation: RustGIS currently has no continuous image-texture fill.
fn native_picture_fill_layers(cim: &Value) -> Vec<Value> {
    let mut found = Vec::new();
    find_cim_layers(cim, "CIMPictureFill", &mut found);
    found
        .into_iter()
        .filter_map(|layer| {
            let base64 = picture_layer_base64(layer)?;
            let size = find_number(layer, &["height", "size", "width"]).unwrap_or(6.0).clamp(1.0, 80.0);
            let spacing_x = find_number(layer, &["separationX", "spacingX", "separation"]).unwrap_or(size * 1.5).clamp(1.0, 200.0);
            let spacing_y = find_number(layer, &["separationY", "spacingY", "separation"]).unwrap_or(size * 1.5).clamp(1.0, 200.0);
            Some(json!({
                "pattern": {
                    "kind": "dots",
                    "marker": {"Picture": base64},
                    "size": size,
                    "spacing": [spacing_x, spacing_y]
                }
            }))
        })
        .collect()
}

/// Represent CIM picture strokes as picture markers repeated along a RustGIS line stroke.
fn native_picture_strokes(cim: &Value) -> Vec<Value> {
    let mut found = Vec::new();
    find_cim_layers(cim, "CIMPictureStroke", &mut found);
    found
        .into_iter()
        .filter_map(|layer| {
            let base64 = picture_layer_base64(layer)?;
            let size = find_number(layer, &["height", "size", "width"]).unwrap_or(8.0).clamp(1.0, 80.0);
            let interval = find_number(layer, &["interval", "separation", "spacing", "width"]).unwrap_or(size).clamp(1.0, 500.0);
            let rotate = layer.get("rotateWithLine").and_then(Value::as_bool).unwrap_or(true);
            let angle = find_number(layer, &["rotation", "angle"]).unwrap_or(0.0).clamp(-360.0, 360.0);
            Some(json!({
                "markers": {
                    "mark": {"marker": {"Picture": base64}},
                    "size": size,
                    "interval": interval,
                    "rotate": rotate,
                    "angle": angle
                }
            }))
        })
        .collect()
}

fn count_cim_type(value: &Value, wanted: &str) -> usize {
    match value {
        Value::Object(map) => {
            (if map.get("type").and_then(Value::as_str) == Some(wanted) { 1 } else { 0 })
                + map.values().map(|child| count_cim_type(child, wanted)).sum::<usize>()
        }
        Value::Array(values) => values.iter().map(|child| count_cim_type(child, wanted)).sum(),
        _ => 0,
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

/// Build a native RustGIS StyleItem in the JSON shape used by .rgisstyle libraries.
/// Point pictures stay native markers; picture fills/strokes become repeated picture markers.
/// Continuous ArcGIS textures and gradient effects remain approximations.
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
        find_picture_marker_layer(&item.cim)
            .and_then(tinted_picture_base64)
            .or_else(|| find_image_data_url(&item.cim).and_then(image_base64))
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
    let fill_layers = if geometry == "Polygon" { native_picture_fill_layers(&item.cim) } else { Vec::new() };
    let line_strokes = if geometry == "Polyline" || geometry == "Polygon" { native_picture_strokes(&item.cim) } else { Vec::new() };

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
        "fill_layers": fill_layers,
        "line_strokes": line_strokes,
        "stroke_levels": false,
        "fill_outline_level": null,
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

fn make_unique_style_names(styles: &mut [Value]) -> usize {
    let mut used=HashSet::new();
    let mut renamed=0;
    for style in styles {
        let original=style.get("name").and_then(Value::as_str).unwrap_or("Style").to_string();
        if used.insert(original.to_ascii_lowercase()) { continue; }
        let geometry=style.get("geometry").and_then(Value::as_str).unwrap_or("Style");
        let base=format!("{original} ({geometry})");
        let mut candidate=base.clone();
        let mut suffix=2;
        while !used.insert(candidate.to_ascii_lowercase()) {
            candidate=format!("{base} {suffix}");
            suffix+=1;
        }
        style["name"]=Value::String(candidate);
        renamed+=1;
    }
    renamed
}

fn write_outputs(items: &[StyleItem], output_file: &Path) -> Result<usize> {
    let mut native: Vec<Value> = items.iter().filter_map(native_style_item).collect();
    let renamed_duplicates=make_unique_style_names(&mut native);
    if native.is_empty() { bail!("No symbols in this library could be represented as RustGIS styles."); }
    if !output_file.extension().and_then(|s| s.to_str()).is_some_and(|s| s.eq_ignore_ascii_case("rgisstyle")) {
        bail!("Choose an output filename ending in .rgisstyle.");
    }
    if let Some(parent)=output_file.parent() { if !parent.as_os_str().is_empty() { fs::create_dir_all(parent)?; } }
    let has_style_symbol_layers=native.iter().any(|style| {
        style["fill_layers"].as_array().is_some_and(|layers| !layers.is_empty())
            || style["line_strokes"].as_array().is_some_and(|strokes| !strokes.is_empty())
            || style["stroke_levels"].as_bool().unwrap_or(false)
            || !style["fill_outline_level"].is_null()
    });
    let has_picture_markers=native.iter().any(|style| {
        style.pointer("/renderer/Single/marker/Picture").is_some()
            || style["fill_layers"].as_array().is_some_and(|layers| !layers.is_empty())
            || style["line_strokes"].as_array().is_some_and(|strokes| !strokes.is_empty())
    });
    let has_svg_markers=items.iter().any(|item| {
        let mut picture_layers=Vec::new();
        match native_geometry(item) {
            Some("Point") => {
                if let Some(layer)=find_picture_marker_layer(&item.cim) { picture_layers.push(layer); }
            }
            Some("Polygon") => {
                find_cim_layers(&item.cim,"CIMPictureFill",&mut picture_layers);
                find_cim_layers(&item.cim,"CIMPictureStroke",&mut picture_layers);
            }
            Some("Polyline") => find_cim_layers(&item.cim,"CIMPictureStroke",&mut picture_layers),
            _ => {}
        }
        picture_layers.iter().any(|layer| find_image_data_url(layer).is_some_and(|url| {
            url.starts_with("data:image/svg+xml;")
                && url.split_once(',').is_some_and(|(_,data)| data.trim().len()<=2*1024*1024)
        }))
    });
    let mut requires=Vec::new();
    if has_style_symbol_layers { requires.push("style-symbol-layers"); }
    if has_picture_markers { requires.push("picture-markers"); }
    if has_svg_markers { requires.push("svg-markers"); }
    let document=if requires.is_empty() {
        Value::Array(native)
    } else {
        json!({"format":2,"requires":requires,"styles":native})
    };
    fs::write(output_file, serde_json::to_vec_pretty(&document)?)?;
    Ok(renamed_duplicates)
}


pub fn import_style(source: &Path, output_file: &Path) -> Result<Value> {
    if !source.is_file() { bail!("Select an ArcGIS Pro .stylx style library file."); }
    if !source.extension().and_then(|s| s.to_str()).is_some_and(|s| s.eq_ignore_ascii_case("stylx")) {
        bail!("This version supports ArcGIS Pro .stylx files. Legacy ArcMap .style files use a different binary format and are not yet supported.");
    }
    let items=read_items(source)?;
    let imported=items.iter().filter(|item| native_style_item(item).is_some()).count();
    let skipped=items.len().saturating_sub(imported);
    let picture_fill_items=items.iter().filter(|item| count_cim_type(&item.cim,"CIMPictureFill")>0).count();
    let picture_stroke_items=items.iter().filter(|item| count_cim_type(&item.cim,"CIMPictureStroke")>0).count();
    let picture_fill_preserved_items=items.iter().filter(|item| native_geometry(item)==Some("Polygon") && !native_picture_fill_layers(&item.cim).is_empty()).count();
    let picture_stroke_preserved_items=items.iter().filter(|item| matches!(native_geometry(item), Some("Polyline" | "Polygon")) && !native_picture_strokes(&item.cim).is_empty()).count();
    let polygon_picture_stroke_items=items.iter().filter(|item| native_geometry(item)==Some("Polygon") && count_cim_type(&item.cim,"CIMPictureStroke")>0).count();
    let polygon_picture_stroke_preserved_items=items.iter().filter(|item| native_geometry(item)==Some("Polygon") && !native_picture_strokes(&item.cim).is_empty()).count();
    let gradient_stroke_items=items.iter().filter(|item| count_cim_type(&item.cim,"CIMGradientStroke")>0).count();
    let picture_marker_items=items.iter().filter(|item| {
        native_geometry(item)==Some("Point") && find_image_data_url(&item.cim)
            .and_then(image_base64).is_some()
    }).count();
    let simplified_items=items.iter().filter(|item| {
        ["CIMPictureFill","CIMPictureStroke","CIMGradientStroke","CIMGeometricEffectOffset","CIMPolarContinuousColorRamp"]
            .iter().any(|kind| count_cim_type(&item.cim,kind)>0)
    }).count();
    let renamed_duplicates=write_outputs(&items,output_file)?;
    let mut messages=vec![
        format!("Converted {imported} of {} ArcGIS style item(s) to native RustGIS styles.",items.len()),
        format!("RustGIS style library saved to: {}",output_file.display()),
        format!("{skipped} unsupported item(s) skipped."),
    ];
    if simplified_items>0 {
        messages.push(format!("{simplified_items} symbol(s) were simplified because RustGIS cannot represent all ArcGIS symbol layers and effects."));
    }
    if renamed_duplicates>0 {
        messages.push(format!("{renamed_duplicates} duplicate style name(s) were made unique with geometry suffixes so RustGIS will keep both symbols."));
    }
    if picture_marker_items>0 {
        messages.push(format!("Embedded point marker images preserved in {picture_marker_items} symbol(s)."));
    }
    if picture_fill_items>0 {
        messages.push(format!("Embedded picture fills were converted to repeated image-pattern markers in {picture_fill_preserved_items} of {picture_fill_items} symbol(s); continuous texture placement is approximated."));
    }
    if picture_stroke_items>0 {
        messages.push(format!("Embedded picture strokes were converted to image markers in {picture_stroke_preserved_items} of {picture_stroke_items} symbol(s)."));
    }
    if polygon_picture_stroke_items>0 {
        messages.push(format!("Polygon picture outlines were converted to image-marker strokes in {polygon_picture_stroke_preserved_items} of {polygon_picture_stroke_items} polygon symbol(s); spacing along the boundary is approximated."));
    }
    if gradient_stroke_items>0 {
        messages.push(format!("Gradient strokes in {gradient_stroke_items} symbol(s) are not yet reproduced."));
    }
    Ok(json!({"messages":messages,"style_items":items.len(),"imported_items":imported,"skipped_items":skipped,"simplified_items":simplified_items,"picture_marker_items":picture_marker_items,"renamed_duplicate_names":renamed_duplicates,"picture_fill_items":picture_fill_items,"picture_stroke_items":picture_stroke_items,"picture_fill_preserved_items":picture_fill_preserved_items,"picture_stroke_preserved_items":picture_stroke_preserved_items,"polygon_picture_stroke_items":polygon_picture_stroke_items,"polygon_picture_stroke_preserved_items":polygon_picture_stroke_preserved_items,"gradient_stroke_items":gradient_stroke_items,"output_file":output_file.display().to_string()}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn applies_cim_picture_marker_tint_to_white_alpha_mask() {
        use base64::Engine;
        use image::{ImageFormat, RgbaImage};
        use std::io::Cursor;

        let mut source = RgbaImage::new(1, 1);
        source.put_pixel(0, 0, image::Rgba([255, 255, 255, 200]));
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(source).write_to(&mut png, ImageFormat::Png).unwrap();
        let data = base64::engine::general_purpose::STANDARD.encode(png.into_inner());
        let layer = json!({
            "type":"CIMPictureMarker",
            "url":format!("data:image/png;base64,{data}"),
            "tintColor":{"type":"CIMRGBColor","values":[0,168,132,100]}
        });
        let tinted = tinted_picture_base64(&layer).unwrap();
        let bytes = base64::engine::general_purpose::STANDARD.decode(tinted).unwrap();
        let pixel = image::load_from_memory(&bytes).unwrap().to_rgba8().get_pixel(0,0).0;
        assert_eq!(pixel, [0,168,132,200]);
    }

    #[test]
    fn converts_picture_fills_and_strokes_to_native_image_markers() {
        use base64::Engine;
        use image::{ImageFormat, RgbaImage};
        use std::io::Cursor;

        let mut source = RgbaImage::new(1, 1);
        source.put_pixel(0, 0, image::Rgba([255, 255, 255, 255]));
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(source).write_to(&mut png, ImageFormat::Png).unwrap();
        let data = base64::engine::general_purpose::STANDARD.encode(png.into_inner());
        let url = format!("data:image/png;base64,{data}");
        let picture_layer = |kind: &str, height: f64| json!({
            "type": kind,
            "url": url.clone(),
            "height": height,
            "tintColor": {"type":"CIMRGBColor","values":[0,168,132,100]}
        });
        let polygon = StyleItem {
            name: "Watercolor polygon".into(),
            class: String::new(),
            category: String::new(),
            tags: String::new(),
            cim: json!({
                "type":"CIMPolygonSymbol",
                "symbolLayers":[picture_layer("CIMPictureFill", 9.0), picture_layer("CIMPictureStroke", 6.0)]
            }),
        };
        let line = StyleItem {
            name: "Watercolor line".into(),
            cim: json!({
                "type":"CIMLineSymbol",
                "symbolLayers":[picture_layer("CIMPictureStroke", 6.0)]
            }),
            ..polygon.clone()
        };

        let native_polygon = native_style_item(&polygon).unwrap();
        let native_line = native_style_item(&line).unwrap();
        assert_eq!(native_polygon["fill_layers"].as_array().unwrap().len(), 1);
        assert_eq!(native_polygon["line_strokes"].as_array().unwrap().len(), 1);
        assert_eq!(native_line["line_strokes"].as_array().unwrap().len(), 1);
        assert_eq!(native_polygon["fill_layers"][0]["pattern"]["kind"], "dots");
        assert!(native_polygon["fill_layers"][0]["pattern"]["marker"]["Picture"].as_str().is_some());
        assert!(native_line["line_strokes"][0]["markers"]["mark"]["marker"]["Picture"].as_str().is_some());
        assert!(native_polygon["line_strokes"][0]["markers"]["mark"]["marker"]["Picture"].as_str().is_some());
    }

    #[test]
    fn counts_nested_cim_symbol_layers() {
        let cim=json!({"type":"CIMPolygonSymbol","symbolLayers":[
            {"type":"CIMPictureFill"},
            {"type":"CIMGradientStroke","effects":[{"type":"CIMGeometricEffectOffset"}]},
            {"type":"CIMPictureFill"}
        ]});
        assert_eq!(count_cim_type(&cim,"CIMPictureFill"),2);
        assert_eq!(count_cim_type(&cim,"CIMGradientStroke"),1);
        assert_eq!(count_cim_type(&cim,"CIMGeometricEffectOffset"),1);
        assert_eq!(count_cim_type(&cim,"CIMPointSymbol"),0);
    }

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
    fn converts_stylx_fixture_to_native_library() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("sample.stylx");
        let db = Connection::open(&source).unwrap();
        db.execute("CREATE TABLE CLASSES (ID INTEGER PRIMARY KEY, NAME TEXT)", []).unwrap();
        db.execute("INSERT INTO CLASSES (ID, NAME) VALUES (3, 'Point Symbol'), (5, 'Polygon Symbol')", []).unwrap();
        db.execute("CREATE TABLE ITEMS (ITEM INTEGER, CLASS INTEGER, CATEGORY TEXT, NAME TEXT, TAGS TEXT, CONTENT TEXT)", []).unwrap();
        db.execute("INSERT INTO ITEMS (ITEM, CLASS, CATEGORY, NAME, TAGS, CONTENT) VALUES (1, 3, 'Test', 'Test marker', 'demo', ?1)",
            [r#"{"type":"CIMPointSymbol","image":"data:image/png;base64,\niVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HA\nwCAAAAC0lEQVR42mP8/x8AAwMCAO+/pYQAAAAASUVORK5CYII=\n","symbol":{"type":"CIMSymbolReference","symbol":{"type":"CIMPointSymbol","symbolLayers":[{"type":"CIMCharacterMarker"}]}}}"#.to_string() + "\0"]).unwrap();
        db.execute("INSERT INTO ITEMS (ITEM, CLASS, CATEGORY, NAME, TAGS, CONTENT) VALUES (2, 5, 'Test', 'Test marker', 'demo', ?1)",
            [r#"{"type":"CIMPolygonSymbol","symbolLayers":[{"type":"CIMPictureFill","url":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/pYQAAAAASUVORK5CYII="},{"type":"CIMPictureStroke","url":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/pYQAAAAASUVORK5CYII="}]}"#]).unwrap();
        drop(db);

        let output = temp.path().join("sample.rgisstyle");
        let items=read_items(&source).unwrap();
        assert_eq!(items[0].class,"Point Symbol");
        assert_eq!(items[1].class,"Polygon Symbol");
        let result = import_style(&source, &output).unwrap();
        assert_eq!(result["style_items"], 2);
        assert_eq!(result["imported_items"], 2);
        assert_eq!(result["skipped_items"], 0);
        assert_eq!(result["simplified_items"], 1);
        assert_eq!(result["picture_fill_items"], 1);
        assert_eq!(result["picture_fill_preserved_items"], 1);
        assert_eq!(result["picture_stroke_items"], 1);
        assert_eq!(result["picture_stroke_preserved_items"], 1);
        assert_eq!(result["polygon_picture_stroke_items"], 1);
        assert_eq!(result["polygon_picture_stroke_preserved_items"], 1);
        assert_eq!(result["picture_marker_items"], 1);
        assert_eq!(result["renamed_duplicate_names"], 1);
        assert!(output.is_file());
        let native: Value = serde_json::from_slice(&fs::read(&output).unwrap()).unwrap();
        assert_eq!(native["format"], 2);
        assert_eq!(native["requires"], json!(["style-symbol-layers", "picture-markers"]));
        assert_eq!(native["styles"][0]["name"], "Test marker");
        assert_eq!(native["styles"][0]["geometry"], "Point");
        assert_eq!(native["styles"][0]["renderer"]["Single"]["marker"]["Picture"], "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/pYQAAAAASUVORK5CYII=");
        assert_eq!(native["styles"][1]["name"], "Test marker (Polygon)");
        assert_eq!(native["styles"][1]["geometry"], "Polygon");
        assert!(result["messages"].as_array().unwrap().iter().any(|m| m.as_str().unwrap().contains("picture fills")));
        assert!(result["messages"].as_array().unwrap().iter().any(|m| m.as_str().unwrap().contains("Polygon picture outlines were converted")));

    }
}
