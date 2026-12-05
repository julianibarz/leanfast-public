//! Maps a module's `.olean` files at the addresses they were compacted for, which turns their
//! contents into ordinary Lean objects. Used by the tests and the measurement tool to get
//! real declarations without a Lean runtime; the server gets its objects from Lean itself.

use crate::lean::{Malformed, Obj, constants_in, name_string, tag};
use rustc_hash::{FxHashMap, FxHashSet};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

pub struct Module {
    maps: Vec<(usize, usize)>,
    root: Obj,
    pub name: String,
}

// SAFETY: the mappings are private and read-only.
unsafe impl Send for Module {}
unsafe impl Sync for Module {}

impl Drop for Module {
    fn drop(&mut self) {
        for &(addr, len) in &self.maps {
            // SAFETY: exactly the range `map_part` mapped.
            unsafe { libc::munmap(addr as *mut libc::c_void, len) };
        }
    }
}

fn bad(m: Malformed) -> String {
    format!("malformed .olean: {}", m.0)
}

impl Module {
    /// Maps `module` from the first directory of `search` that has it, with its `.server`
    /// and `.private` parts when it takes part in the module system.
    pub fn open(search: &[PathBuf], module: &str) -> Result<Self, String> {
        let path = olean_export::resolve(search, module).map_err(|e| e.to_string())?;
        let mut m = Module {
            maps: Vec::new(),
            root: Obj::boxed(0),
            name: module.to_owned(),
        };
        m.root = m.map_part(&path)?;
        // SAFETY: the root of a mapped part is a `ModuleData` object.
        if unsafe { m.root.scalar_u8(0) }.map_err(bad)? == 1 {
            m.map_part(&path.with_extension("olean.server"))?;
            m.root = m.map_part(&path.with_extension("olean.private"))?;
        }
        Ok(m)
    }

    fn map_part(&mut self, path: &Path) -> Result<Obj, String> {
        let at = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
        let file = File::open(path).map_err(|e| at(&e))?;
        let len = file.metadata().map_err(|e| at(&e))?.len() as usize;
        let mut head = [0u8; 96];
        std::os::unix::fs::FileExt::read_exact_at(&file, &mut head, 0).map_err(|e| at(&e))?;
        if &head[..5] != b"olean" || head[5] != 2 {
            return Err(at(&"not a version 2 .olean file"));
        }
        if head[6] & 1 == 0 {
            return Err(at(&"written by a Lean without GMP"));
        }
        let word = |i: usize| u64::from_le_bytes(head[i..i + 8].try_into().expect("8 bytes"));
        let (base, root) = (word(80) as usize, word(88) as usize);
        // SAFETY: a fresh private read-only mapping; NOREPLACE fails instead of displacing
        // whatever already lives at the address.
        let p = unsafe {
            libc::mmap(
                base as *mut libc::c_void,
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE | libc::MAP_FIXED_NOREPLACE,
                file.as_raw_fd(),
                0,
            )
        };
        if p == libc::MAP_FAILED || p as usize != base {
            return Err(at(&format!(
                "cannot map at its base address {base:#x}: {}",
                std::io::Error::last_os_error()
            )));
        }
        self.maps.push((base, len));
        // A part that adds nothing is only a header whose root lies in an earlier part.
        if !self.maps.iter().any(|&(b, l)| root >= b && root < b + l) {
            return Err(at(&"root object outside the module's files"));
        }
        Ok(Obj(root as *const u8))
    }

    /// The modules this one imports directly.
    pub fn imports(&self) -> Result<Vec<String>, String> {
        // SAFETY: `ModuleData.imports` is an array of `Import`, whose first field is a name.
        unsafe {
            let imports = self.root.field(0).and_then(|a| a.array()).map_err(bad)?;
            imports
                .iter()
                .map(|i| i.field(0).and_then(|n| name_string(n)).map_err(bad))
                .collect()
        }
    }

    /// The module's `ConstantInfo` objects, in the file's order (that of a hash table).
    pub fn constants(&self) -> Result<&[Obj], String> {
        // SAFETY: `ModuleData.constants` is an array that lives as long as the mapping.
        unsafe { self.root.field(2).and_then(|a| a.array()).map_err(bad) }
    }

    /// The constants in an order Lean could have added them in: every constant after those
    /// it mentions, and each inductive block as types, constructors, recursors.
    pub fn in_dependency_order(&self) -> Result<Vec<Constant>, String> {
        let consts = self.constants()?;
        let mut all = Vec::with_capacity(consts.len());
        let mut by_name = FxHashMap::default();
        for &info in consts {
            let c = unsafe { Constant::read(info) }.map_err(bad)?;
            by_name.insert(c.name.clone(), all.len());
            all.push(c);
        }
        // Block members share the group of the block's first type; a constructor finds it
        // through its type.
        let lead = |c: &Constant| c.block.as_ref().and_then(|b| by_name.get(b)).copied();
        let groups: Vec<usize> = all
            .iter()
            .enumerate()
            .map(|(i, c)| match lead(c) {
                Some(t) if c.kind == tag::INFO_CTOR => lead(&all[t]).unwrap_or(t),
                Some(t) => t,
                None => i,
            })
            .collect();
        let group_of = |c: &Constant| groups[by_name[&c.name]];
        let mut members: FxHashMap<usize, Vec<usize>> = FxHashMap::default();
        for (i, &g) in groups.iter().enumerate() {
            members.entry(g).or_default().push(i);
        }
        let mut order = Vec::with_capacity(all.len());
        let mut state: FxHashMap<usize, bool> = FxHashMap::default();
        let mut roots: Vec<usize> = members.keys().copied().collect();
        roots.sort_by(|a, b| all[*a].name.cmp(&all[*b].name));
        for root in roots {
            let mut stack = vec![(root, false)];
            while let Some((g, expanded)) = stack.pop() {
                if expanded {
                    let mut ms = members[&g].clone();
                    ms.sort_by_key(|&i| (all[i].rank(), all[i].name.clone()));
                    order.extend(ms);
                    state.insert(g, true);
                    continue;
                }
                if state.contains_key(&g) {
                    continue;
                }
                state.insert(g, false);
                stack.push((g, true));
                let mut deps: Vec<usize> = members[&g]
                    .iter()
                    .flat_map(|&i| all[i].uses.iter())
                    .filter_map(|n| by_name.get(n))
                    .map(|&i| group_of(&all[i]))
                    .filter(|d| *d != g && !state.contains_key(d))
                    .collect();
                deps.sort_by(|a, b| all[*b].name.cmp(&all[*a].name));
                deps.dedup();
                stack.extend(deps.into_iter().map(|d| (d, false)));
            }
        }
        let mut slots: Vec<Option<Constant>> = all.into_iter().map(Some).collect();
        Ok(order
            .into_iter()
            .map(|i| slots[i].take().expect("each constant is ordered once"))
            .collect())
    }
}

/// The `Name` object of a `ConstantInfo`.
///
/// # Safety
/// `info` is a live `ConstantInfo`.
pub unsafe fn name_of(info: Obj) -> Obj {
    unsafe {
        info.field(0)
            .and_then(|v| v.field(0))
            .and_then(|cv| cv.field(0))
            .unwrap_or(Obj::boxed(0))
    }
}

#[derive(Clone, Debug)]
pub struct Constant {
    pub info: Obj,
    pub name: String,
    /// `ConstantInfo` constructor index.
    pub kind: usize,
    /// Unsafe or partial: outside what a kernel checks.
    pub unchecked: bool,
    /// For an inductive type or recursor, the first type of its block; for a constructor,
    /// its type.
    pub block: Option<String>,
    /// Names of the constants it mentions.
    pub uses: Vec<String>,
}

impl Constant {
    fn rank(&self) -> usize {
        match self.kind {
            tag::INFO_INDUCT => 0,
            tag::INFO_CTOR => 1,
            tag::INFO_REC => 2,
            _ => 3,
        }
    }

    /// # Safety
    /// `info` is a live `ConstantInfo`.
    unsafe fn read(info: Obj) -> Result<Self, Malformed> {
        unsafe {
            let kind = info.ctor()?;
            let val = info.field(0)?;
            let cv = val.field(0)?;
            let name = name_string(cv.field(0)?)?;
            let mut seen = FxHashSet::default();
            let mut used = Vec::new();
            constants_in(cv.field(2)?, &mut seen, &mut used)?;
            let first = |list: Obj| -> Result<Option<String>, Malformed> {
                match list.list()?.first() {
                    Some(&n) => Ok(Some(name_string(n)?)),
                    None => Ok(None),
                }
            };
            let (unchecked, block) = match kind {
                tag::AXIOM => (val.scalar_u8(0)? != 0, None),
                tag::DEFN => {
                    constants_in(val.field(1)?, &mut seen, &mut used)?;
                    (val.scalar_u8(0)? != 1, None)
                }
                tag::THM => {
                    constants_in(val.field(1)?, &mut seen, &mut used)?;
                    (false, None)
                }
                tag::OPAQUE => {
                    constants_in(val.field(1)?, &mut seen, &mut used)?;
                    (val.scalar_u8(0)? != 0, None)
                }
                tag::QUOT => (false, None),
                tag::INFO_INDUCT => (val.scalar_u8(1)? != 0, first(val.field(3)?)?),
                tag::INFO_CTOR => {
                    let induct = val.field(1)?;
                    used.push(induct);
                    (val.scalar_u8(0)? != 0, Some(name_string(induct)?))
                }
                tag::INFO_REC => {
                    for r in val.field(6)?.list()? {
                        used.push(r.field(0)?);
                        constants_in(r.field(2)?, &mut seen, &mut used)?;
                    }
                    (val.scalar_u8(1)? != 0, first(val.field(1)?)?)
                }
                _ => return Err(Malformed("unexpected constant tag")),
            };
            let mut uses = Vec::with_capacity(used.len());
            for n in used {
                uses.push(name_string(n)?);
            }
            Ok(Constant {
                info,
                name,
                kind,
                unchecked,
                block,
                uses,
            })
        }
    }
}
