//! In-memory SCM acceptance model. No Windows service APIs or system changes.
use anyhow::{Result, ensure};

const NAME: &str = "OnePC Plus Node";
#[derive(Default)]
struct MockScm {
    installed: bool,
    running: bool,
    fail_start: bool,
    events: Vec<(&'static str, &'static str)>,
}
impl MockScm {
    fn install(&mut self, admin_approved: bool) -> Result<()> {
        ensure!(admin_approved, "Отмена установки");
        if self.running {
            return Ok(());
        }
        let created = !self.installed;
        if created {
            self.events.push((NAME, "create-auto"));
            self.installed = true;
        }
        self.events.push((NAME, "start"));
        if self.fail_start {
            if created {
                self.uninstall();
            }
            anyhow::bail!("Ошибка старта")
        }
        self.running = true;
        Ok(())
    }
    fn reboot(&mut self) {
        self.running = self.installed && !self.fail_start;
    }
    fn uninstall(&mut self) {
        if self.running {
            self.events.push((NAME, "stop"));
            self.running = false;
        }
        if self.installed {
            self.events.push((NAME, "delete"));
            self.installed = false;
        }
    }
}
#[test]
fn mock_scm_lifecycle() -> Result<()> {
    let mut scm = MockScm::default();
    assert!(scm.install(false).is_err());
    assert!(scm.events.is_empty());
    scm.install(true)?;
    scm.install(true)?;
    scm.reboot();
    assert!(scm.running);
    scm.uninstall();
    scm.uninstall();
    scm.reboot();
    assert!(!scm.installed && !scm.running);
    assert_eq!(
        scm.events,
        [
            (NAME, "create-auto"),
            (NAME, "start"),
            (NAME, "stop"),
            (NAME, "delete")
        ]
    );
    Ok(())
}
#[test]
fn mock_scm_start_failure() {
    let mut scm = MockScm {
        fail_start: true,
        ..Default::default()
    };
    assert!(scm.install(true).is_err());
    assert!(!scm.installed && !scm.running);
    assert_eq!(scm.events.last(), Some(&(NAME, "delete")));
}
