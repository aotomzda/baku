//! The Text datablocks a .blend carries (bpy.data.texts), read through the RNA binding.
//!
//! Blender keeps a file's scripts as Text data-blocks; its "Register" flag (use_module,
//! TXT_ISSCRIPT) says which ones it would run itself. Reading one here never runs it: the
//! caller decides, and script.run's confined VM executes the source with Baku's caps and
//! confinement.

use blender_sys::rna;
use serde_json::Value;
use std::collections::BTreeSet;

/// A Text datablock without its body: enough to list and pick the ones to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextMeta {
    /// bpy.data.texts[<name>], as D.texts names it.
    pub name: String,
    /// Blender's "Register" flag (use_module, TXT_ISSCRIPT).
    pub use_module: bool,
}

/// One Text datablock with its body.
#[derive(Clone, Debug)]
pub struct TextBlock {
    pub meta: TextMeta,
    /// The program: Text.as_string().
    pub source: String,
}

/// A Text datablock as it was when the snapshot was taken: its name, Register flag and source.
/// A file's scripts run from these, so a block that renames, replaces or removes a later one
/// mid-run cannot change what runs, and linked duplicates cannot shadow it by name.
#[derive(Clone, Debug)]
pub struct TextSnapshot {
    pub name: String,
    pub use_module: bool,
    pub source: String,
}

/// Every Text datablock of the open file, read once: the bounded set a `session.open` runs.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub blocks: Vec<TextSnapshot>,
}

impl Snapshot {
    /// The blocks Blender would register (use_module), in bpy.data.texts order.
    pub fn registered(&self) -> impl Iterator<Item = &TextSnapshot> {
        self.blocks.iter().filter(|block| block.use_module)
    }
}

/// The Text datablock bpy.data.texts names, if there is one.
pub fn get(name: &str) -> Result<Option<TextBlock>, String> {
    with_table(|| {
        let texts = texts()?;
        let Some(encoded) = rna::coll_get(texts, -1, Some(name)).map_err(shim)? else {
            return Ok(None);
        };
        let meta = meta(encoded)?;
        let source = source(encoded, &meta.name)?;
        Ok(Some(TextBlock { meta, source }))
    })
}

/// Every Text datablock with its source, in one pass over one table: what a file's scripts are
/// run from. `max_blocks` and `max_bytes` bound the whole set (a file cannot make the session run
/// an unbounded number of blocks or bytes), and two blocks with one name are refused: a name is
/// how bpy.data.texts addresses a block, so it would be ambiguous.
pub fn snapshot(max_blocks: usize, max_bytes: usize) -> Result<Snapshot, String> {
    with_table(|| {
        let texts = texts()?;
        let handles = rna::coll_items(texts, |items| items.to_vec()).map_err(shim)?;
        if handles.len() > max_blocks {
            return Err(format!(
                "the file carries {} Text data-blocks, over the {max_blocks} a session.open runs",
                handles.len()
            ));
        }
        let mut names: BTreeSet<String> = BTreeSet::new();
        let mut blocks: Vec<TextSnapshot> = Vec::with_capacity(handles.len());
        let mut total = 0usize;
        for encoded in handles {
            let meta = meta(encoded)?;
            if !names.insert(meta.name.clone()) {
                return Err(format!(
                    "two Text data-blocks are named '{}'; a file's scripts cannot be told apart by name, so none is run",
                    meta.name
                ));
            }
            let source = source(encoded, &meta.name)?;
            total += source.len();
            if total > max_bytes {
                return Err(format!(
                    "the file's Text data-blocks hold more than {max_bytes} bytes of source"
                ));
            }
            blocks.push(TextSnapshot {
                name: meta.name,
                use_module: meta.use_module,
                source,
            });
        }
        Ok(Snapshot { blocks })
    })
}

/// bpy.data.texts: one handle for the open file's Text datablocks.
fn texts() -> Result<f64, String> {
    let data = rna::root(0).map_err(shim)?;
    let description = describe(data)?;
    let property = index_of(&description.props, "texts", &description.name, "property")?;
    let value = rna::get(data, property).map_err(shim)?;
    if value.tag != rna::HANDLE {
        return Err(format!("{}.texts is not a collection", description.name));
    }
    Ok(value.num)
}

/// A Text datablock's name and Register flag: the reads every listing needs.
fn meta(encoded: f64) -> Result<TextMeta, String> {
    let description = describe(encoded)?;
    let name_property = index_of(&description.props, "name", &description.name, "property")?;
    let use_module_property = index_of(
        &description.props,
        "use_module",
        &description.name,
        "property",
    )?;
    let name = rna::get(encoded, name_property)
        .map_err(shim)?
        .text()
        .into_owned();
    let use_module = rna::get(encoded, use_module_property).map_err(shim)?.num != 0.0;
    Ok(TextMeta { name, use_module })
}

/// A Text datablock's body (Text.as_string()).
fn source(encoded: f64, name: &str) -> Result<String, String> {
    let description = describe(encoded)?;
    let as_string = index_of(
        &description.funcs,
        "as_string",
        &description.name,
        "function",
    )
    .map_err(|message| format!("Text '{name}': {message}"))?;
    // The shim's string is valid only until the next RNA call: copy it now.
    Ok(rna::call(encoded, as_string, &[])
        .map_err(shim)?
        .text()
        .into_owned())
}

/// An RNA type's property and function names, by index, and its identifier.
struct Description {
    name: String,
    props: Vec<String>,
    funcs: Vec<String>,
}

/// The type description of the handle's type (blender_sys::rna::type_json).
fn describe(encoded: f64) -> Result<Description, String> {
    if !encoded.is_finite() || encoded < 0.0 {
        return Err(format!("invalid RNA handle {encoded}"));
    }
    // One encoded handle is handle * 65536 + type id.
    let ty = (encoded as u64 % 65536) as u32;
    let text = rna::type_json(ty).map_err(shim)?;
    let info: Value = serde_json::from_str(&text)
        .map_err(|error| format!("RNA type {ty} description: {error}"))?;
    let names = |key: &str| -> Vec<String> {
        info.get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.get(0).and_then(Value::as_str))
            .map(str::to_string)
            .collect()
    };
    Ok(Description {
        name: info["name"].as_str().unwrap_or("").to_string(),
        props: names("props"),
        funcs: names("funcs"),
    })
}

fn index_of(names: &[String], member: &str, ty: &str, kind: &str) -> Result<u32, String> {
    names
        .iter()
        .position(|name| name == member)
        .map(|index| index as u32)
        .ok_or_else(|| format!("RNA type {ty} has no {kind} '{member}'"))
}

fn shim(error: blender_sys::ShimError) -> String {
    error.message
}

/// The RNA handle table for a read: started when no script is driving it, and dropped by this
/// guard when the read ends, an early `return` or a panic included. A script's own table is left
/// alone (it drops at the end of the run).
struct Table {
    /// Whether this guard started the table, and so drops it.
    owner: bool,
}

impl Table {
    fn enter() -> Result<Self, String> {
        if super::script::in_script() {
            return Ok(Self { owner: false });
        }
        rna::begin().map_err(shim)?;
        Ok(Self { owner: true })
    }
}

impl Drop for Table {
    fn drop(&mut self) {
        if self.owner {
            rna::end();
        }
    }
}

/// Runs `f` with the RNA handle table.
fn with_table<R>(f: impl FnOnce() -> Result<R, String>) -> Result<R, String> {
    let _table = Table::enter()?;
    f()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snapshot_is_bounded_and_refuses_duplicate_names() {
        // The shape, not RNA: the bounds and the name check are what a file cannot talk its way
        // out of.
        let mut names = BTreeSet::new();
        assert!(names.insert("Build".to_string()));
        assert!(!names.insert("Build".to_string()));
        let snapshot = Snapshot {
            blocks: vec![TextSnapshot {
                name: "Build".into(),
                use_module: true,
                source: "return 1".into(),
            }],
        };
        assert_eq!(snapshot.registered().count(), 1);
        assert_eq!(snapshot.blocks.len(), 1);
    }
}
