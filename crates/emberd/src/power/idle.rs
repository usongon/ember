//! An assertion belongs to the daemon process. macOS also releases it on process death.
use super::native;
use crate::error::Result;

#[derive(Default)]
pub struct IdleAssertion {
    id: Option<u32>,
}

impl IdleAssertion {
    pub fn is_held(&self) -> bool {
        self.id.is_some()
    }

    pub fn acquire(&mut self) -> Result<()> {
        if self.is_held() { return Ok(()); }
        let mut id = 0;
        native::check_io("IOPMAssertionCreateWithName", unsafe { native::ember_create_idle_assertion(&mut id) })?;
        self.id = Some(id);
        Ok(())
    }

    pub fn protected(&self) -> Option<bool> {
        match self.id {
            Some(id) => native::optional_bool(unsafe { native::ember_idle_assertion_level(id) }),
            None => Some(false),
        }
    }

    pub fn release(&mut self) -> Result<()> {
        if let Some(id) = self.id {
            native::check_io("IOPMAssertionRelease", unsafe { native::IOPMAssertionRelease(id) })?;
            self.id = None;
        }
        Ok(())
    }
}

impl Drop for IdleAssertion {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releasing_an_unowned_assertion_does_nothing() {
        let mut guard = IdleAssertion::default();
        assert_eq!(guard.protected(), Some(false));
        guard.release().unwrap();
        assert!(!guard.is_held());
    }

    #[test]
    fn an_owned_assertion_is_verified_and_released() {
        let mut guard = IdleAssertion::default();
        guard.acquire().unwrap();
        let id = guard.id;
        assert_eq!(guard.protected(), Some(true));
        guard.acquire().unwrap();
        assert_eq!(guard.id, id);
        guard.release().unwrap();
        assert!(!guard.is_held());
        assert_eq!(guard.protected(), Some(false));
        assert_eq!(unsafe { native::ember_idle_assertion_level(id.unwrap()) }, -1);
    }
}
