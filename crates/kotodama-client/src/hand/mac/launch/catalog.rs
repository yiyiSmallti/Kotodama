//! Resolve names on the machine that will open the app. The gateway never
//! needs a list of installed software or a filesystem path.
use anyhow::{bail, ensure, Context, Result};
use kotodama_proto::MacApp;
use objc2::{rc::autoreleasepool, runtime::NSObjectProtocol, sel};
use objc2_app_kit::{NSRunningApplication, NSWorkspace};
use objc2_foundation::{ns_string, NSArray, NSBundle, NSString, NSURL};
use std::path::{Path, PathBuf};

fn key(s: &str) -> String {
    s.to_lowercase().split_whitespace().collect()
}

#[derive(Default)]
struct Matches {
    exact: Vec<PathBuf>,
    short: Vec<PathBuf>,
}

impl Matches {
    fn consider(&mut self, path: PathBuf, names: &[String], query: &str) {
        // A complete display name wins over "Edge" in "Microsoft Edge".
        // Never launch on a fuzzy/substring match.
        let list = if names.iter().any(|s| key(s) == query) {
            &mut self.exact
        } else if query.chars().count() >= 3
            && names.iter().any(|s| {
                s.split_whitespace()
                    .next_back()
                    .is_some_and(|w| key(w) == query)
            })
        {
            &mut self.short
        } else {
            return;
        };
        if !list.contains(&path) {
            list.push(path)
        }
    }
    fn unique(self) -> Result<Option<PathBuf>> {
        let mut candidates = if self.exact.is_empty() {
            self.short
        } else {
            self.exact
        };
        ensure!(candidates.len() <= 1, "ambiguous installed application");
        Ok(candidates.pop())
    }
}

fn app_names(path: &Path) -> Option<Vec<String>> {
    let bundle = NSBundle::bundleWithPath(&NSString::from_str(path.to_str()?))?;
    let id = bundle.bundleIdentifier()?.to_string();
    // Do not reopen ourselves or run a helper nested inside another bundle.
    if id == "dev.kotodama.app" {
        return None;
    }
    let executable = PathBuf::from(bundle.executablePath()?.to_string());
    if !executable.is_file()
        || !executable
            .canonicalize()
            .ok()?
            .starts_with(path.canonicalize().ok()?)
    {
        return None;
    }
    let mut names = vec![path.file_stem()?.to_str()?.to_string(), id];
    for field in [
        ns_string!("CFBundleDisplayName"),
        ns_string!("CFBundleName"),
    ] {
        if let Some(s) = bundle
            .objectForInfoDictionaryKey(field)
            .and_then(|v| v.downcast::<NSString>().ok())
        {
            names.push(s.to_string());
        }
        // Command-line helpers can have a different preferred language than Finder.
        if bundle.respondsToSelector(sel!(localizedStringForKey:value:table:localizations:)) {
            for language in [
                ns_string!("zh-Hans"),
                ns_string!("zh-Hant"),
                ns_string!("en"),
            ] {
                let v = bundle.localizedStringForKey_value_table_localizations(
                    field,
                    Some(ns_string!("")),
                    Some(ns_string!("InfoPlist")),
                    &NSArray::from_slice(&[language]),
                );
                if *v != *field && !v.is_empty() {
                    names.push(v.to_string())
                }
            }
        }
    }
    Some(names)
}

fn installed(name: &str) -> Result<Option<PathBuf>> {
    ensure!(MacApp::valid_name(name), "invalid application name");
    let query = key(name);
    let mut roots = vec![
        PathBuf::from("/System/Applications"),
        PathBuf::from("/Applications"),
        PathBuf::from("/System/Library/CoreServices/Applications"),
    ];
    if let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        roots.push(home.join("Applications"))
    }
    let mut matches = Matches::default();
    let mut visit = |path: PathBuf| {
        if let Some(names) = autoreleasepool(|_| app_names(&path)) {
            matches.consider(path, &names, &query);
        }
    };
    // Enumerate installed bundles only. A development build, download,
    // mounted installer or backup must never shadow the installed app.
    for root in roots {
        if root.is_symlink() {
            continue;
        }
        let mut pending = vec![(root, 0)];
        while let Some((dir, depth)) = pending.pop() {
            let Ok(items) = std::fs::read_dir(dir) else {
                continue;
            };
            for item in items.flatten() {
                if !item.file_type().is_ok_and(|t| t.is_dir())
                    || item.file_name().as_encoded_bytes().starts_with(b".")
                {
                    continue;
                }
                let path = item.path();
                if path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
                {
                    visit(path);
                } else if depth < 5 && path.extension().is_none_or(|ext| ext == "localized") {
                    // Don't walk arbitrary trees or look inside other packages.
                    pending.push((path, depth + 1));
                }
            }
        }
    }
    for fixed in [MacApp::Safari, MacApp::Finder] {
        visit(super::bundle(&fixed)?);
    }
    matches.unique()
}

pub(super) fn browser() -> Result<PathBuf> {
    // Ask Launch Services for the HTTPS handler. This URL is only a scheme
    // probe. No network request, document, or query is passed to the app.
    let probe = NSURL::URLWithString(ns_string!("https://example.invalid/")).unwrap();
    let path = NSWorkspace::sharedWorkspace()
        .URLForApplicationToOpenURL(&probe)
        .and_then(|url| url.path())
        .context("no default browser")?;
    let path = PathBuf::from(path.to_string());
    ensure!(
        path.is_absolute()
            && path.extension().is_some_and(|ext| ext == "app")
            && app_names(&path).is_some(),
        "no default browser"
    );
    Ok(path)
}

/// Compare the actual bundle, including its location. A different copy with
/// the same display name or bundle identifier must not receive the next step.
pub(super) fn frontmost() -> Option<PathBuf> {
    autoreleasepool(|_| {
        // The input thread has no AppKit run loop. Read the current PID on
        // every poll, then ask AppKit only for the bundle's immutable URL.
        let pid = super::super::sys::front()?;
        let path = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?
            .bundleURL()?
            .path()?;
        PathBuf::from(path.to_string()).canonicalize().ok()
    })
}

pub(super) fn lookup(name: &str) -> Result<PathBuf> {
    match installed(name)? {
        Some(path) => Ok(path),
        None => bail!("no matching installed application"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_names_and_unique_aliases_only() {
        let mut m = Matches::default();
        let mut add =
            |path: &str, label: &str| m.consider(path.into(), &[label.to_owned()], "studio");
        add("a", "One Studio");
        add("b", "Two Studio");
        add("c", "Studio");
        assert_eq!(m.unique().unwrap(), Some("c".into()));
        let mut m = Matches::default();
        for p in ["a", "b"] {
            m.consider(p.into(), &["One Studio".to_owned()], "studio")
        }
        assert!(m.unique().is_err());
        let mut m = Matches::default();
        m.consider("a".into(), &["Calculator".to_owned()], "calc");
        assert_eq!(m.unique().unwrap(), None);
    }
    #[test]
    fn lookup_never_accepts_a_path_or_command() {
        for name in [
            "/Applications/Example.app",
            "--args",
            "App;echo",
            "file:///foo",
            "../Example",
            "A\nB",
        ] {
            assert!(installed(name).is_err());
        }
    }
    #[test]
    #[ignore = "read-only check of the installed applications on a Mac"]
    fn resolve_locally_without_starting_an_app() {
        let mut missing = vec![];
        for name in std::env::var("KOTODAMA_TEST_APPS").unwrap().split(',') {
            let start = std::time::Instant::now();
            let actual = lookup(name);
            println!("{name}: {actual:?} {:?}", start.elapsed());
            if !actual.is_ok_and(|p| p.is_dir()) {
                missing.push(name.to_string());
            }
        }
        assert!(installed("NonexistentTestApp908673").unwrap().is_none());
        println!("browser: {:?}", browser().unwrap());
        assert!(frontmost().is_some_and(|path| path.is_dir()));
        assert!(missing.is_empty(), "{missing:?}");
    }
}
