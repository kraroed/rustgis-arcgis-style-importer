mod protocol;
mod style_converter;
mod tools;
use anyhow::anyhow;
use std::panic::{catch_unwind,AssertUnwindSafe};
fn main(){let result=match protocol::read_request(){Err(e)=>Err(e),Ok(req) if req.abi!=1=>Err(anyhow!("this plugin speaks ABI 1, RustGIS sent {}",req.abi)),Ok(req)=>catch_unwind(AssertUnwindSafe(||tools::dispatch(&req))).unwrap_or_else(|_|Err(anyhow!("the importer hit an internal error")))};protocol::finish(result);}
