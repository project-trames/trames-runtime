// SPDX-License-Identifier: GPL-3.0-or-later
//! Only additional creator UIDs use this directory. Existing counts
//! advance independently of directory publication.
use super::quota;
use trames_shared::state::Catalog;

#[derive(Default)]
pub(crate) struct CreatorAccounts(Catalog<quota::Accounts>);
impl quota::Registry for CreatorAccounts {
    fn with<T>(&self, f: impl Fn(&mut quota::Accounts) -> T) -> T {
        self.0.edit(f)
    }
    fn inspect<T>(&self, f: impl Fn(&quota::Accounts) -> T) -> T {
        self.0.inspect(f)
    }
}
