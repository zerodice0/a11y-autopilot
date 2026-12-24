//! Application inventory and Launch Services requests through NSWorkspace.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use block2::RcBlock;
use objc2::rc::{autoreleasepool, Retained};
use objc2_app_kit::{
    NSApplicationActivationOptions, NSRunningApplication, NSWorkspace, NSWorkspaceOpenConfiguration,
};
use objc2_foundation::{NSArray, NSBundle, NSError, NSFileManager, NSString, NSURL};

use super::apps;
use crate::backend::{AppInfo, BackendError, BackendResult, InstalledApp, OpenRequest};
use crate::safety::forbidden_reason;

fn path_url(path: &str) -> Retained<NSURL> {
    NSURL::fileURLWithPath(&NSString::from_str(path))
}

fn bundle_text(bundle: &NSBundle, key: &str) -> Option<String> {
    bundle
        .objectForInfoDictionaryKey(&NSString::from_str(key))?
        .downcast::<NSString>()
        .ok()
        .map(|v| v.to_string())
        .filter(|v| !v.is_empty())
}

fn installed(url: &NSURL, running: Option<&NSRunningApplication>) -> Option<InstalledApp> {
    let path = url.path()?.to_string();
    let bundle = NSBundle::bundleWithURL(url);
    let id = running
        .and_then(NSRunningApplication::bundleIdentifier)
        .or_else(|| bundle.as_ref()?.bundleIdentifier())?
        .to_string();
    let file_name = Path::new(&path).file_stem()?.to_string_lossy();
    let mut aliases = vec![file_name.into_owned()];
    if let Some(bundle) = &bundle {
        aliases.extend(
            ["CFBundleDisplayName", "CFBundleName", "CFBundleExecutable"]
                .iter()
                .filter_map(|key| bundle_text(bundle, key)),
        );
    }
    let name = running
        .and_then(NSRunningApplication::localizedName)
        .map(|s| s.to_string())
        .or_else(|| {
            bundle
                .as_ref()
                .and_then(|bundle| bundle_text(bundle, "CFBundleDisplayName"))
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| aliases[0].clone());
    aliases.retain(|alias| alias != &name);
    aliases.sort_unstable();
    aliases.dedup();
    let pid = running
        .and_then(|app| u32::try_from(app.processIdentifier()).ok())
        .filter(|&pid| pid > 0);
    Some(InstalledApp {
        id,
        name,
        path,
        aliases,
        pid,
    })
}

pub fn installed_apps() -> BackendResult<Vec<InstalledApp>> {
    autoreleasepool(|_| {
        let mut seen = HashSet::new();
        let mut apps = Vec::new();
        let mut add = |app: InstalledApp| {
            let path = PathBuf::from(&app.path);
            let identity = path.canonicalize().unwrap_or(path);
            if seen.insert(identity) {
                apps.push(app);
            }
        };
        for app in &NSWorkspace::sharedWorkspace().runningApplications() {
            if let Some(url) = app.bundleURL() {
                add_if_installed(&url, Some(&app), &mut add);
            }
        }
        let mut roots = vec![
            PathBuf::from("/Applications"),
            PathBuf::from("/System/Applications"),
        ];
        if let Some(home) = NSFileManager::defaultManager()
            .homeDirectoryForCurrentUser()
            .path()
        {
            roots.push(PathBuf::from(home.to_string()).join("Applications"));
        }
        while let Some(root) = roots.pop() {
            let Ok(entries) = root.read_dir() else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("app"))
                {
                    if let Some(path) = path.to_str() {
                        add_if_installed(&path_url(path), None, &mut add);
                    }
                } else if path.extension().is_none()
                    && entry.file_type().is_ok_and(|kind| kind.is_dir())
                {
                    roots.push(path);
                }
            }
        }
        apps.sort_unstable_by(|a, b| a.name.cmp(&b.name).then_with(|| a.path.cmp(&b.path)));
        Ok(apps)
    })
}

pub(super) fn installed_app_at_path(path: &str) -> Option<InstalledApp> {
    autoreleasepool(|_| {
        let url = path_url(path);
        let mut result = None;
        add_if_installed(&url, None, &mut |app| result = Some(app));
        result
    })
}

fn add_if_installed(
    url: &NSURL,
    running: Option<&NSRunningApplication>,
    add: &mut impl FnMut(InstalledApp),
) {
    // Extensions are not independently launchable even if they are running.
    if url
        .pathExtension()
        .is_some_and(|ext| ext.to_string().eq_ignore_ascii_case("app"))
    {
        if let Some(app) = installed(url, running) {
            add(app);
        }
    }
}

fn allowed(app: &InstalledApp) -> BackendResult<()> {
    let info = AppInfo {
        name: app.name.clone(),
        bundle_id: Some(app.id.clone()),
        process: Path::new(&app.path)
            .file_stem()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        pid: app.pid.unwrap_or(0),
        aliases: app.aliases.clone(),
        handle: String::new(),
    };
    forbidden_reason(&info).map_or(Ok(()), |why| Err(BackendError::failed(why)))
}

fn check_destination(url: &NSURL) -> BackendResult<()> {
    let destination = installed(url, None).ok_or_else(|| {
        BackendError::failed(
            "could not establish the destination application's bundle identity; nothing was opened",
        )
    })?;
    allowed(&destination)
}

fn running_at(app: &InstalledApp) -> Option<Retained<NSRunningApplication>> {
    let apps =
        NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(&app.id));
    let wanted = Path::new(&app.path);
    let canonical = wanted.canonicalize().ok();
    apps.iter().find(|running| {
        running
            .bundleURL()
            .and_then(|url| url.path())
            .is_some_and(|path| {
                let path = path.to_string();
                let path = Path::new(&path);
                path == wanted
                    || canonical.as_ref().is_some_and(|canonical| {
                        path.canonicalize().ok().as_ref() == Some(canonical)
                    })
            })
    })
}

fn item_url(item: &str) -> BackendResult<Retained<NSURL>> {
    if Path::new(item).is_absolute() {
        return Ok(path_url(item));
    }
    if item == "~" || item.starts_with("~/") {
        let home = NSFileManager::defaultManager()
            .homeDirectoryForCurrentUser()
            .path()
            .ok_or_else(|| {
                BackendError::failed("could not determine the current user's home directory")
            })?;
        let home = home.to_string();
        return Ok(path_url(&format!("{home}{}", &item[1..])));
    }
    NSURL::URLWithString(&NSString::from_str(item))
        .filter(|url| url.scheme().is_some())
        .ok_or_else(|| {
            BackendError::failed("expected an absolute file path or a URL with a scheme")
        })
}

fn launch(
    workspace: &NSWorkspace,
    app: &NSURL,
    item: Option<&NSURL>,
    activate: bool,
) -> BackendResult<Option<AppInfo>> {
    let config = NSWorkspaceOpenConfiguration::configuration();
    config.setActivates(activate);
    config.setAllowsRunningApplicationSubstitution(false);
    config.setPromptsUserIfNeeded(false);
    let (send, receive) = mpsc::sync_channel(1);
    let done = RcBlock::new(move |app: *mut NSRunningApplication, error: *mut NSError| {
        // SAFETY: NSWorkspace supplies borrowed objects, valid for the callback's lifetime.
        let result = unsafe {
            if let Some(error) = error.as_ref() {
                Err(BackendError::failed(format!(
                    "Launch Services could not open the target: {}",
                    error.localizedDescription()
                )))
            } else {
                Ok(app.as_ref().and_then(apps::running_info))
            }
        };
        let _ = send.try_send(result);
    });
    if let Some(item) = item {
        workspace.openURLs_withApplicationAtURL_configuration_completionHandler(
            &NSArray::from_slice(&[item]),
            app,
            &config,
            Some(&done),
        );
    } else {
        workspace.openApplicationAtURL_configuration_completionHandler(app, &config, Some(&done));
    }
    // NSWorkspace calls this completion on its own queue, not the caller's run loop.
    receive.recv_timeout(Duration::from_secs(8)).map_err(|_| {
        BackendError::failed(
            "Launch Services did not confirm the request; check whether it opened before retrying",
        )
    })?
}

pub fn open(request: &OpenRequest) -> BackendResult<Option<AppInfo>> {
    autoreleasepool(|_| {
        let workspace = NSWorkspace::sharedWorkspace();
        match request {
            OpenRequest::App { app, activate } => {
                allowed(app)?;
                let url = path_url(&app.path);
                check_destination(&url)?;
                if let Some(running) = running_at(app) {
                    if running.isHidden() {
                        if !running.unhide() {
                            return Err(BackendError::failed(
                                "macOS did not unhide the running application",
                            ));
                        }
                        if !activate {
                            return Ok(apps::running_info(&running));
                        }
                    }
                    if apps::has_normal_window(running.processIdentifier() as u32) {
                        if *activate
                            && !running.isActive()
                            && !running.activateWithOptions(NSApplicationActivationOptions::empty())
                        {
                            return Err(BackendError::failed(
                                "macOS denied activation of the running application",
                            ));
                        }
                        return Ok(apps::running_info(&running));
                    }
                }
                launch(&workspace, &url, None, *activate)
            }
            OpenRequest::Item {
                item,
                with,
                reveal,
                activate,
            } => {
                let item = item_url(item)?;
                if *reveal {
                    if !item.isFileURL() {
                        return Err(BackendError::failed(
                            "only file URLs can be revealed in Finder",
                        ));
                    }
                    if !item
                        .path()
                        .is_some_and(|path| NSFileManager::defaultManager().fileExistsAtPath(&path))
                    {
                        return Err(BackendError::failed(
                            "the file or directory to reveal does not exist",
                        ));
                    }
                    let finder_id = NSString::from_str("com.apple.finder");
                    let finder = workspace
                        .URLForApplicationWithBundleIdentifier(&finder_id)
                        .ok_or_else(|| {
                            BackendError::failed("Launch Services could not locate Finder")
                        })?;
                    check_destination(&finder)?;
                    workspace.activateFileViewerSelectingURLs(&NSArray::from_slice(&[&*item]));
                    return Ok(
                        NSRunningApplication::runningApplicationsWithBundleIdentifier(&finder_id)
                            .firstObject()
                            .as_deref()
                            .and_then(apps::running_info),
                    );
                }
                let destination = if let Some(app) = with {
                    allowed(app)?;
                    path_url(&app.path)
                } else {
                    workspace.URLForApplicationToOpenURL(&item).ok_or_else(|| {
                        BackendError::failed(
                            "Launch Services found no default application for this item",
                        )
                    })?
                };
                check_destination(&destination)?;
                launch(&workspace, &destination, Some(&item), *activate)
            }
        }
    })
}
