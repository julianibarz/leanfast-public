//! The full input identity of a check and its BLAKE3 key. A cached result is replayed only when every
//! field matches.
//!
//! What is in it: the file's bytes, the arguments (the file name as given: it is printed in every
//! message), the main module name (derived from the file's path relative to the working directory), the
//! `LEAN*` environment other than `LEAN_PATH`, the toolchain, the engine, and the dependencies.
//! `LEAN_PATH` itself is a different string for every check (a per-check overlay directory is put in
//! front), so dependencies are identified by what they contain, see [`Deps`].

use std::fmt;

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Key(pub [u8; 32]);

impl Key {
    /// The hash of a file's bytes alone, for what is known by its contents whatever the rest of the
    /// request is.
    pub fn of_contents(contents: &[u8]) -> Key {
        Key(*blake3::hash(contents).as_bytes())
    }

    pub fn hex(&self) -> String {
        let mut s = String::with_capacity(64);
        for b in self.0 {
            s.push(char::from_digit((b >> 4) as u32, 16).unwrap());
            s.push(char::from_digit((b & 15) as u32, 16).unwrap());
        }
        s
    }

    pub fn from_hex(s: &str) -> Option<Key> {
        let b = s.as_bytes();
        if b.len() != 64 {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, pair) in b.chunks(2).enumerate() {
            let hi = (pair[0] as char).to_digit(16)?;
            let lo = (pair[1] as char).to_digit(16)?;
            if pair[0].is_ascii_uppercase() || pair[1].is_ascii_uppercase() {
                return None;
            }
            out[i] = (hi * 16 + lo) as u8;
        }
        Some(Key(out))
    }
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.hex()[..16])
    }
}

/// How the things a check can import are identified.
#[derive(Clone, Copy, Debug)]
pub enum Deps<'a> {
    /// The engine fingerprinted the import closure by content (`Engine::dependency_fingerprint`).
    Fingerprint(&'a str),
    /// Every search-path root is a static root (absolute paths, in search order); their contents are
    /// covered by the configured generation id.
    StaticRoots(&'a [String]),
    /// The contents are not known. Such a key only serves to share a check among identical requests
    /// that are in flight at the same moment; nothing is stored or replayed under it.
    Unknown { cwd: &'a str, lean_path: &'a str },
}

impl Deps<'_> {
    pub fn cacheable(&self) -> bool {
        !matches!(self, Deps::Unknown { .. })
    }

    pub fn label(&self) -> &'static str {
        match self {
            Deps::Fingerprint(_) => "fingerprint",
            Deps::StaticRoots(_) => "static",
            Deps::Unknown { .. } => "unknown",
        }
    }
}

/// Everything that can change what `lean FILE` prints or returns.
pub struct Identity<'a> {
    pub contents: &'a [u8],
    /// Arguments after the program name; the file name is among them, as given.
    pub argv: &'a [String],
    pub main_module: Option<&'a str>,
    /// The `LEAN*` environment that counts, without `LEAN_PATH`, sorted by name.
    pub env: &'a [(String, String)],
    pub toolchain_id: &'a str,
    /// Generation id of the static roots (configuration: `deps_fingerprint`).
    pub generation: &'a str,
    pub deps: Deps<'a>,
    /// Results of different engines are never mixed.
    pub engine_id: &'a str,
}

impl Identity<'_> {
    pub fn key(&self) -> Key {
        let mut h = blake3::Hasher::new_derive_key("leanfast 2026-11 whole-file result identity v2");
        let mut field = |b: &[u8]| {
            h.update(&(b.len() as u64).to_le_bytes());
            h.update(b);
        };
        field(self.toolchain_id.as_bytes());
        field(self.generation.as_bytes());
        field(self.engine_id.as_bytes());
        field(&(self.argv.len() as u64).to_le_bytes());
        for a in self.argv {
            field(a.as_bytes());
        }
        field(&(self.env.len() as u64).to_le_bytes());
        for (k, v) in self.env {
            field(k.as_bytes());
            field(v.as_bytes());
        }
        match self.main_module {
            Some(m) => {
                field(b"module");
                field(m.as_bytes());
            }
            None => field(b"_stdin"),
        }
        match self.deps {
            Deps::Fingerprint(fp) => {
                field(b"fingerprint");
                field(fp.as_bytes());
            }
            Deps::StaticRoots(roots) => {
                field(b"static");
                field(&(roots.len() as u64).to_le_bytes());
                for r in roots {
                    field(r.as_bytes());
                }
            }
            Deps::Unknown { cwd, lean_path } => {
                field(b"unknown");
                field(cwd.as_bytes());
                field(lean_path.as_bytes());
            }
        }
        field(self.contents);
        Key(*h.finalize().as_bytes())
    }
}

pub fn checksum(bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bytes).as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base<'a>(argv: &'a [String], env: &'a [(String, String)]) -> Identity<'a> {
        Identity {
            contents: b"theorem t : True := trivial\n",
            argv,
            main_module: None,
            env,
            toolchain_id: "tc",
            generation: "gen",
            deps: Deps::StaticRoots(&[]),
            engine_id: "stock",
        }
    }

    #[test]
    fn every_field_counts() {
        let argv = vec!["a.lean".to_string()];
        let env = vec![("LEAN_SYSROOT".to_string(), "/p".to_string())];
        let k0 = base(&argv, &env).key();
        assert_eq!(k0, base(&argv, &env).key());
        let mut keys = vec![k0];
        let argv2 = vec!["b.lean".to_string()];
        keys.push(base(&argv2, &env).key());
        let env2 = vec![("LEAN_SYSROOT".to_string(), "/q".to_string())];
        keys.push(base(&argv, &env2).key());
        keys.push(base(&argv, &[]).key());
        keys.push(Identity { contents: b"x", ..base(&argv, &env) }.key());
        keys.push(Identity { main_module: Some("A"), ..base(&argv, &env) }.key());
        keys.push(Identity { main_module: Some("_stdin"), ..base(&argv, &env) }.key());
        keys.push(Identity { toolchain_id: "tc2", ..base(&argv, &env) }.key());
        keys.push(Identity { generation: "gen2", ..base(&argv, &env) }.key());
        keys.push(Identity { engine_id: "pipe", ..base(&argv, &env) }.key());
        let roots = vec!["/r".to_string()];
        keys.push(Identity { deps: Deps::StaticRoots(&roots), ..base(&argv, &env) }.key());
        keys.push(Identity { deps: Deps::Fingerprint("f1"), ..base(&argv, &env) }.key());
        keys.push(Identity { deps: Deps::Fingerprint("f2"), ..base(&argv, &env) }.key());
        keys.push(Identity { deps: Deps::Unknown { cwd: "/w", lean_path: "/o" }, ..base(&argv, &env) }.key());
        keys.push(Identity { deps: Deps::Unknown { cwd: "/w", lean_path: "/o2" }, ..base(&argv, &env) }.key());
        keys.push(Identity { deps: Deps::Unknown { cwd: "/v", lean_path: "/o" }, ..base(&argv, &env) }.key());
        let n = keys.len();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), n);
        assert!(Deps::Fingerprint("x").cacheable() && Deps::StaticRoots(&[]).cacheable());
        assert!(!Deps::Unknown { cwd: "", lean_path: "" }.cacheable());
    }

    #[test]
    fn hex_round_trip() {
        let k = base(&[], &[]).key();
        assert_eq!(Key::from_hex(&k.hex()), Some(k));
        assert_eq!(Key::from_hex("zz"), None);
    }
}
