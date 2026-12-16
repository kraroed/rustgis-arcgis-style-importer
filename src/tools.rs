use anyhow::Result;
use serde_json::Value;
use std::path::Path;
use crate::{protocol::Request,style_converter};
pub fn dispatch(r:&Request)->Result<Value>{if r.kind!="tool"{anyhow::bail!("Unsupported request kind '{}'.",r.kind);}if r.id!="import-arcgis-style"{anyhow::bail!("Unknown tool '{}'.",r.id);}let source=r.text("path")?;let output=r.text("out_path")?;style_converter::import_style(Path::new(&source),Path::new(&output))}
