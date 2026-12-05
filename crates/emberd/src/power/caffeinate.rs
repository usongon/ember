//! P1：caffeinate -i -w <pid> 替代 IOKit assertion FFI。
//! 真机回归锁（2026-12-06 Mac mini）：assertion 出现 "on behalf of Process ID"，
//! kill watched pid 后 assertion 自动释放（pmset -g assertions 证据）。崩溃安全由平台构造保证。
use crate::error::{Error, Result};
use std::process::{Child, Command};

pub struct CaffeinateGuard {
    child: Option<Child>,
}

impl CaffeinateGuard {
    pub fn new() -> Self { CaffeinateGuard { child: None } }

    pub fn spawn(&mut self, watched_pid: u32) -> Result<()> {
        if self.is_alive() { return Ok(()); }
        let child = Command::new("/usr/bin/caffeinate")
            .args(["-i", "-w", &watched_pid.to_string()])
            .spawn()
            .map_err(|e| Error::Power(format!("caffeinate spawn 失败：{e}")))?;
        self.child = Some(child);
        Ok(())
    }

    pub fn kill(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    pub fn is_alive(&mut self) -> bool {
        match self.child.as_mut() {
            Some(c) => matches!(c.try_wait(), Ok(None)),
            None => false,
        }
    }
}

impl Default for CaffeinateGuard {
    fn default() -> Self { Self::new() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_watches_pid_and_kill_releases() {
        let mut g = CaffeinateGuard::new();
        assert!(!g.is_alive());
        //  watching 测试进程自身 pid：caffeinate -i -w <self> 持有 assertion 直到本进程退出。
        g.spawn(std::process::id()).unwrap();
        assert!(g.is_alive());
        g.kill();
        assert!(!g.is_alive());
    }

    #[test]
    fn spawn_idempotent_when_alive() {
        let mut g = CaffeinateGuard::new();
        g.spawn(std::process::id()).unwrap();
        g.spawn(std::process::id()).unwrap(); // 不应重复 spawn
        assert!(g.is_alive());
        g.kill();
    }

    #[test]
    fn watched_pid_exit_releases_assertion() {
        // 真机回归锁：spawn 一个短命子进程作为 watched，caffeinate 应随其退出而退出。
        let mut watched = Command::new("/bin/sleep").arg("0.3").spawn().unwrap();
        let pid = watched.id();
        let mut g = CaffeinateGuard::new();
        g.spawn(pid).unwrap();
        assert!(g.is_alive());
        let _ = watched.wait();
        // caffeinate -w 在 watched 退出后自行退出
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(!g.is_alive(), "watched pid 退出后 caffeinate 应自动释放");
        g.kill();
    }
}