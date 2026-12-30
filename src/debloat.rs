//! Offers to remove Windows' own screenshot tool and photo viewer for the current user,
//! and puts back what it removed on uninstall.

use windows::core::HSTRING;
use windows::Management::Deployment::{DeploymentOptions, PackageManager};

use crate::install::Target;

/// Values here are the family names of the packages SVEG removed.
pub(crate) const REMOVED: &str = r"Software\SVEG\Removed";

pub(crate) struct App {
    family: &'static str,
    pub name: &'static str,
    loses: &'static str,
    /// Microsoft Store product id, for when registering again fails.
    pub store: &'static str,
}

/// The only packages SVEG ever removes or registers.
const APPS: [App; 2] = [
    App {
        family: "Microsoft.ScreenSketch_8wekyb3d8bbwe",
        name: "Snipping Tool",
        loses: "screen recording and text extraction, which SVEG does not have",
        store: "9MZ95KL8MR0L",
    },
    App {
        family: "Microsoft.Windows.Photos_8wekyb3d8bbwe",
        name: "Photos",
        loses: "its video trimming and editing extras",
        store: "9WZDNCRFJBH4",
    },
];

/// The package operations, all for the current user only.
pub(crate) trait Packages {
    /// Full names of the installed packages of a family.
    fn installed(&self, family: &str) -> Result<Vec<String>, String>;
    fn remove(&self, full_name: &str) -> Result<(), String>;
    /// Registers a package that is still staged on the machine.
    fn register(&self, family: &str) -> Result<(), String>;
}

pub(crate) struct Windows;

fn text(e: windows::core::Error) -> String {
    format!("{} ({:#010x})", e.message().trim(), e.code().0)
}

impl Packages for Windows {
    fn installed(&self, family: &str) -> Result<Vec<String>, String> {
        let found = PackageManager::new()
            .and_then(|m| {
                // An empty user id means the current user, which needs no elevation.
                m.FindPackagesByUserSecurityIdPackageFamilyName(&HSTRING::new(), &family.into())
            })
            .map_err(text)?;
        found
            .into_iter()
            .map(|p| Ok(p.Id().and_then(|id| id.FullName()).map_err(text)?.to_string()))
            .collect()
    }

    fn remove(&self, full_name: &str) -> Result<(), String> {
        PackageManager::new()
            .and_then(|m| m.RemovePackageAsync(&full_name.into())?.join())
            .map(drop)
            .map_err(text)
    }

    fn register(&self, family: &str) -> Result<(), String> {
        PackageManager::new()
            .and_then(|m| {
                m.RegisterPackageByFamilyNameAndOptionalPackagesAsync(
                    &family.into(),
                    None,
                    DeploymentOptions::None,
                    None,
                    None,
                )?
                .join()
            })
            .map(drop)
            .map_err(text)
    }
}

fn question(app: &App) -> String {
    format!(
        "Remove the Windows {} app for your account?\n\n\
         Its processes are closed and it can no longer run, which saves memory and CPU.\n\n\
         You lose {}.\n\
         This also deletes the app's settings and local data, which uninstalling SVEG \
         cannot restore.\n\n\
         Windows updates or your company may install it again. \
         Uninstalling SVEG tries to restore the app.",
        app.name, app.loses
    )
}

/// Asks about each installed app and removes the ones accepted. Returns what failed.
pub(crate) fn offer(
    target: &Target,
    packages: &impl Packages,
    mut ask: impl FnMut(&str) -> bool,
) -> Vec<String> {
    let mut failures = Vec::new();
    for app in &APPS {
        let result = (|| {
            let installed = packages.installed(app.family)?;
            if installed.is_empty() || !ask(&question(app)) {
                return Ok(());
            }
            // Recorded first and kept on failure, which may come after the package is gone.
            // Restoring checks what is installed, so a stale record is harmless.
            target.set_dword(REMOVED, app.family, 1)?;
            installed.iter().try_for_each(|name| packages.remove(name))
        })();
        if let Err(e) = result {
            failures.push(format!("Could not remove {}.\n{e}", app.name));
        }
    }
    failures
}

/// Puts back what SVEG removed. Returns what failed, whose record is kept.
pub(crate) fn restore(
    target: &Target,
    packages: &impl Packages,
) -> Vec<(&'static App, String)> {
    let mut failures = Vec::new();
    for app in &APPS {
        let result = (|| {
            if target.get(REMOVED, app.family)?.is_none() {
                return Ok(());
            }
            if packages.installed(app.family)?.is_empty() {
                packages.register(app.family)?;
            }
            target.delete_value(REMOVED, app.family)
        })();
        if let Err(e) = result {
            failures.push((app, e));
        }
    }
    target.delete_if_empty(REMOVED);
    target.delete_if_empty(r"Software\SVEG");
    failures
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::tests::Scratch;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Fake {
        installed: RefCell<Vec<&'static str>>,
        blocked: bool,
        calls: RefCell<Vec<String>>,
    }

    impl Fake {
        fn with_both() -> Fake {
            Fake {
                installed: RefCell::new(vec![APPS[0].family, APPS[1].family]),
                ..Default::default()
            }
        }

        fn call(&self, what: String) -> Result<(), String> {
            self.calls.borrow_mut().push(what);
            if self.blocked {
                return Err("blocked by policy".into());
            }
            Ok(())
        }
    }

    impl Packages for Fake {
        fn installed(&self, family: &str) -> Result<Vec<String>, String> {
            let has = self.installed.borrow().contains(&family);
            Ok(has.then(|| family.to_string()).into_iter().collect())
        }

        fn remove(&self, full_name: &str) -> Result<(), String> {
            self.call(format!("remove {full_name}"))?;
            self.installed.borrow_mut().retain(|f| *f != full_name);
            Ok(())
        }

        fn register(&self, family: &str) -> Result<(), String> {
            self.call(format!("register {family}"))
        }
    }

    fn recorded(s: &Scratch, app: usize) -> bool {
        s.0.get(REMOVED, APPS[app].family).unwrap().is_some()
    }

    #[test]
    fn saying_no_changes_nothing() {
        let s = Scratch::new("no");
        let fake = Fake::with_both();
        let mut asked = 0;
        assert!(offer(&s.0, &fake, |q| {
            assert!(q.contains("local data"));
            asked += 1;
            false
        })
        .is_empty());
        assert_eq!(asked, 2);
        assert!(fake.calls.borrow().is_empty());
        assert!(!recorded(&s, 0) && !recorded(&s, 1));
    }

    #[test]
    fn removes_only_the_accepted_app_and_restores_it() {
        let s = Scratch::new("yes");
        let fake = Fake::with_both();
        assert!(offer(&s.0, &fake, |q| q.contains("Snipping Tool")).is_empty());
        // A second install does not ask about what is gone and keeps the record.
        assert!(offer(&s.0, &fake, |q| {
            assert!(q.contains("Photos"));
            false
        })
        .is_empty());
        assert!(recorded(&s, 0) && !recorded(&s, 1));

        assert!(restore(&s.0, &fake).is_empty());
        assert!(!recorded(&s, 0));
        assert_eq!(
            *fake.calls.borrow(),
            [
                format!("remove {}", APPS[0].family),
                format!("register {}", APPS[0].family)
            ]
        );
    }

    #[test]
    fn failures_are_reported_and_keep_the_record() {
        let s = Scratch::new("blocked");
        let mut fake = Fake::with_both();
        fake.blocked = true;
        assert_eq!(offer(&s.0, &fake, |_| true).len(), 2);
        assert!(recorded(&s, 0) && recorded(&s, 1));

        // Still installed, so there is nothing to register and the record goes.
        assert!(restore(&s.0, &fake).is_empty());
        assert!(!recorded(&s, 0) && !recorded(&s, 1));
        assert!(!fake.calls.borrow().iter().any(|c| c.starts_with("register")));

        fake.blocked = false;
        assert!(offer(&s.0, &fake, |_| true).is_empty());
        fake.blocked = true;
        // Uninstalling SVEG's other settings must not drop the record of a failed restore.
        assert_eq!(restore(&s.0, &fake).len(), 2);
        s.uninstall();
        assert!(recorded(&s, 0) && recorded(&s, 1));
    }

    /// Read-only query of the real packages.
    #[test]
    #[ignore]
    fn real_query() {
        for app in &APPS {
            println!("{}: {:?}", app.name, Windows.installed(app.family).unwrap());
        }
    }
}
