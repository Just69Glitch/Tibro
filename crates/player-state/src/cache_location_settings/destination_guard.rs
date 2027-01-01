//! Conservative, read-only destination proof. This does not normalize saved text.

use crate::{Error, corrupt};
use player_core::cache_location_settings::CACHE_LOCATION_PATH_MAX_BYTES;
use std::{
    fs,
    path::{Component, Path, PathBuf},
};

pub(super) struct GuardedPath {
    lexical: Vec<String>,
    prospective: Vec<String>,
}

impl GuardedPath {
    pub(super) fn new(path: &Path) -> Result<Self, Error> {
        validate_raw(path)?;
        let prospective = resolve(path)?;
        // Keep the final original name even when that name redirects elsewhere.
        let lexical = match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => {
                let mut parent = resolve(parent)?;
                parent.push(name);
                parent
            }
            _ => prospective.clone(),
        };
        Ok(Self {
            lexical: comparison_parts(&lexical)?,
            prospective: comparison_parts(&prospective)?,
        })
    }

    /// The same for a film or subtitle file. One that lies on a network, or on a drive that is
    /// not there or locked, has nothing in common with a folder on a drive of this computer.
    /// Without this, one film on an unplugged stick meant no previews for any film.
    pub(super) fn check_disjoint_from_file(&self, file: &Path) -> Result<(), Error> {
        let drive = file.ancestors().last().unwrap_or(file);
        let on_this_computer =
            !on_network(drive) && fs::canonicalize(drive).is_ok_and(|real| !on_network(&real));
        if file.is_absolute() && !on_this_computer {
            return Ok(());
        }
        self.check_disjoint(&Self::new(file)?)
    }

    pub(super) fn check_disjoint(&self, other: &Self) -> Result<(), Error> {
        for left in [&self.lexical, &self.prospective] {
            for right in [&other.lexical, &other.prospective] {
                // If no supported component establishes a difference within
                // the shorter path, either original may contain the other.
                if left
                    .iter()
                    .zip(right.iter())
                    .all(|(a, b)| possibly_equal(a, b))
                {
                    return Err(corrupt("cache destination may overlap protected path"));
                }
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
fn on_network(path: &Path) -> bool {
    use std::path::Prefix;
    matches!(path.components().next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)))
}

#[cfg(not(windows))]
fn on_network(_: &Path) -> bool {
    false
}

fn text(path: &Path) -> Result<&str, Error> {
    let text = path
        .to_str()
        .ok_or_else(|| corrupt("unprovable cache destination path"))?;
    if text.is_empty()
        || text.len() > CACHE_LOCATION_PATH_MAX_BYTES
        || text.contains('\0')
        || !path.is_absolute()
    {
        return Err(corrupt("unprovable cache destination path"));
    }
    Ok(text)
}

#[cfg(windows)]
fn validate_raw(path: &Path) -> Result<(), Error> {
    use std::path::Prefix;
    let text = text(path)?;
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return Err(corrupt("unsupported cache destination namespace"));
    };
    let verbatim = match prefix.kind() {
        Prefix::Disk(_) => false,
        Prefix::VerbatimDisk(_) => true,
        _ => return Err(corrupt("unsupported cache destination namespace")),
    };
    let prefix_text = prefix
        .as_os_str()
        .to_str()
        .ok_or_else(|| corrupt("unsupported cache destination namespace"))?;
    let suffix = &text[prefix_text.len()..];
    if !suffix.starts_with(['\\', '/']) || (verbatim && suffix.contains('/')) {
        return Err(corrupt("ambiguous cache destination namespace"));
    }
    // Inspect raw separators: components() intentionally hides ordinary dot
    // components, which must not disappear before this proof is performed.
    for part in suffix.split(['\\', '/']).filter(|part| !part.is_empty()) {
        if part == "."
            || part == ".."
            || part.ends_with(['.', ' '])
            || part
                .chars()
                .any(|ch| ch <= '\u{1f}' || ['<', '>', ':', '"', '|', '?', '*'].contains(&ch))
        {
            return Err(corrupt("ambiguous cache destination component"));
        }
        let base = part.split('.').next().unwrap_or(part).trim_end_matches(' ');
        if ["CON", "PRN", "AUX", "NUL"]
            .iter()
            .any(|name| base.eq_ignore_ascii_case(name))
            || (base.is_ascii()
                && base.len() == 4
                && (base[..3].eq_ignore_ascii_case("COM") || base[..3].eq_ignore_ascii_case("LPT"))
                && matches!(base.as_bytes()[3], b'1'..=b'9'))
            || ["COM¹", "COM²", "COM³", "LPT¹", "LPT²", "LPT³"]
                .iter()
                .any(|name| base.eq_ignore_ascii_case(name))
        {
            return Err(corrupt("ambiguous cache destination component"));
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn validate_raw(path: &Path) -> Result<(), Error> {
    let text = text(path)?;
    if text.split('/').any(|part| part == "." || part == "..") {
        return Err(corrupt("ambiguous cache destination component"));
    }
    Ok(())
}

fn resolve(path: &Path) -> Result<PathBuf, Error> {
    validate_raw(path)?;
    let mut ancestor = path.to_owned();
    let mut missing = Vec::new();
    // The raw path envelope bounds both traversal and retained components.
    for _ in 0..=CACHE_LOCATION_PATH_MAX_BYTES {
        match fs::symlink_metadata(&ancestor) {
            Ok(_) => {
                // In particular, a dangling reparse/link is an error here;
                // canonicalization failure never becomes a missing suffix.
                let mut resolved = fs::canonicalize(&ancestor)?;
                validate_raw(&resolved)?;
                for component in missing.iter().rev() {
                    resolved.push(component);
                }
                validate_raw(&resolved)?;
                return Ok(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = ancestor
                    .file_name()
                    .ok_or_else(|| corrupt("cache destination anchor unavailable"))?
                    .to_os_string();
                missing.push(name);
                if !ancestor.pop() {
                    return Err(corrupt("cache destination anchor unavailable"));
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(corrupt("cache destination ancestor limit exceeded"))
}

fn comparison_parts(path: &Path) -> Result<Vec<String>, Error> {
    validate_raw(path)?;
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            #[cfg(windows)]
            Component::Prefix(prefix) => {
                use std::path::Prefix;
                let disk = match prefix.kind() {
                    Prefix::Disk(disk) | Prefix::VerbatimDisk(disk) => disk,
                    _ => return Err(corrupt("unsupported cache destination anchor")),
                };
                parts.push(format!("{}:", char::from(disk).to_ascii_uppercase()));
            }
            Component::RootDir => parts.push(String::from("/")),
            Component::Normal(part) => {
                parts.push(
                    part.to_str()
                        .ok_or_else(|| corrupt("unprovable cache destination component"))?
                        .to_owned(),
                );
            }
            _ => return Err(corrupt("unprovable cache destination component")),
        }
    }
    Ok(parts)
}

fn possibly_equal(left: &str, right: &str) -> bool {
    #[cfg(windows)]
    {
        // Unicode casing/length is not a Windows filesystem identity oracle. But a name with
        // foreign letters is a plain one only if each of them has a plain form, like the Kelvin sign.
        match (left.is_ascii(), right.is_ascii()) {
            (true, true) => left.eq_ignore_ascii_case(right),
            (false, false) => true,
            _ => {
                left.to_lowercase() == right.to_lowercase()
                    || left.to_uppercase() == right.to_uppercase()
            }
        }
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}
