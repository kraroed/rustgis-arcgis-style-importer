use anyhow::{anyhow,Context,Result};
use serde::Deserialize;
use serde_json::{json,Value};
use std::{collections::HashMap,io::{self,BufRead,Write}};
#[derive(Debug,Deserialize)]
pub struct Request{#[serde(default="one")]pub abi:u32,pub kind:String,pub id:String,#[serde(default)]pub params:Value,#[serde(default)]pub layers:HashMap<String,Value>,#[serde(default)]pub lang:String,#[serde(default)]pub panel:Value}
fn one()->u32{1}
impl Request{pub fn text(&self,n:&str)->Result<String>{match self.params.get(n).and_then(Value::as_str).map(str::trim){Some(s)if !s.is_empty()=>Ok(s.to_string()),_=>Err(anyhow!("missing parameter '{n}'"))}}}
pub fn read_request()->Result<Request>{let mut s=String::new();io::stdin().lock().read_line(&mut s).context("reading the request")?;serde_json::from_str(&s).context("parsing the request")}
fn send(v:&Value){let mut o=io::stdout().lock();let _=writeln!(o,"{v}");let _=o.flush();}
pub fn finish(r:Result<Value>){match r{Ok(v)=>send(&json!({"ok":v})),Err(e)=>send(&json!({"error":format!("{e:#}")}))}}
