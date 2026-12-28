//! Snapshot the entry point and every included function library once.
//! Iterative DFS rejects cycles and imports a shared dependency only once.
use super::*;

pub struct File {
    pub path: String,
    pub text: String,
}

struct Pending {
    index: usize,
    imports: alloc::vec::IntoIter<String>,
}

fn imports(index: usize, file: &File) -> Outcome<Pending> {
    let dir = file.path.rsplit_once('/').map_or("", |(d, _)| d);
    let mut list = Vec::new();
    for (i, text) in file.text.lines().enumerate() {
        let ("include", arg) = split(text) else { continue };
        let relative = arg.strip_prefix('/').unwrap_or(arg);
        if arg.len() > 255 || !arg.ends_with(".nosh") || relative.split('/').any(|p| {
            p.is_empty() || matches!(p, "." | "..") || !p.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        }) || list.len() >= 32 {
            return Err(format!("{}:{}: invalid include", file.path, i + 1).into());
        }
        let path = if arg.starts_with('/') { arg.into() } else { format!("{}/{}", dir, arg) };
        list.push(path);
    }
    Ok(Pending { index, imports: list.into_iter() })
}

pub fn load(
    path: &str, text: String, mut resolve: impl FnMut(&str) -> Outcome<String>,
    mut contents: impl FnMut(&str) -> Outcome<String>,
) -> Outcome<Vec<File>> {
    if text.len() > 32768 { return Err(format!("{} exceeds 32 KiB", path).into()); }
    let mut total = text.len();
    let mut files = alloc::vec![File { path: path.into(), text }];
    let mut stack = alloc::vec![imports(0, &files[0])?];
    while let Some(parent) = stack.last_mut() {
        let Some(path) = parent.imports.next() else { stack.pop(); continue };
        let path = resolve(&path)?;
        if let Some(index) = files.iter().position(|f| f.path == path) {
            if stack.iter().any(|frame| frame.index == index) {
                return Err(format!("include cycle at {}", path).into());
            }
            continue;
        }
        if files.len() >= 32 || stack.len() >= 16 { return Err("too many includes".into()); }
        let text = contents(&path)?;
        if text.len() > 32768 { return Err(format!("{} exceeds 32 KiB", path).into()); }
        total += text.len();
        if total > 131072 { return Err("included scripts exceed 128 KiB".into()); }
        let file = File { path, text };
        stack.push(imports(files.len(), &file)?);
        files.push(file);
    }
    Ok(files)
}
