//! Signed-in account profile details from Apple, with account-bound async guards.
//!
//! Missing fields are kept distinct from an inactive subscription. Profile state and avatar cache
//! entries are cleared on sign-out/account switch; stale completions are dropped by both the
//! catalog and account epoch guards.

use lyra_core::Artwork;

use super::{AccountUi, Load, Lyra};

impl Lyra {
    fn wants_account_profile(&self) -> bool {
        !self.offline_mode
            && self.be.catalog.supports_account_profile()
            && (self.settings.creds.signed_in()
                || (self.be.mock && matches!(self.settings.account, AccountUi::SignedIn { .. })))
    }

    pub fn load_account_profile(&mut self) {
        if !self.wants_account_profile() || !self.can_spawn() {
            return;
        }
        self.account_profile_seq = self.account_profile_seq.wrapping_add(1);
        let seq = self.account_profile_seq;
        let catalog_epoch = self.catalog_gen;
        let account_epoch = self.settings.epoch();
        if self.account_profile.ready().is_none() {
            self.account_profile = Load::Loading;
            self.bump_account_profile_revision();
        }
        self.spawn(
            "account profile",
            move |be| be.catalog.account_profile(),
            move |s, result| s.finish_account_profile(catalog_epoch, account_epoch, seq, result),
        );
    }

    fn finish_account_profile(
        &mut self,
        catalog_epoch: u64,
        account_epoch: super::account::AccountEpoch,
        seq: u64,
        result: lyra_core::Result<lyra_core::AccountProfile>,
    ) -> bool {
        if catalog_epoch != self.catalog_gen
            || seq != self.account_profile_seq
            || !account_epoch.current()
        {
            return false;
        }
        match result {
            Ok(profile) => {
                // A fresh monotonic avatar generation ensures an in-flight completion from a
                // previous session or profile can never match this account's cache key.
                self.account_avatar_epoch = self.account_avatar_epoch.wrapping_add(1);
                self.account_profile = Load::Ready(profile);
                self.bump_account_profile_revision();
                true
            }
            Err(_) => {
                // Never log profile fields or raw response bodies.
                log::debug!("account profile unavailable");
                if self.account_profile.ready().is_some() {
                    return false;
                }
                self.account_profile = Load::Failed(tr!("account.profile_unavailable").to_string());
                self.bump_account_profile_revision();
                true
            }
        }
    }

    fn bump_account_profile_revision(&mut self) {
        self.account_profile_revision = self.account_profile_revision.wrapping_add(1);
    }

    /// Account-scoped avatar cache key; differs across accounts and cannot alias covers/artists.
    pub fn account_avatar_key(&self, art: &Artwork) -> String {
        crate::art::account_avatar_key(self.account_avatar_epoch, art)
    }

    pub fn account_avatar_picture(&self, art: &Artwork) -> Option<&crate::art::Art> {
        self.art.get_key(&self.account_avatar_key(art))
    }

    pub fn request_account_avatar(&mut self, art: &Artwork, px: u32) {
        if self.offline_mode || art.url_template.is_empty() {
            return;
        }
        let key = self.account_avatar_key(art);
        self.account_avatar_keys.insert(key.clone());
        self.request_image(&key, px, || art.url(px));
    }

    pub(super) fn reset_account_profile_state_for_account(&mut self) {
        self.account_profile = Load::Idle;
        self.account_profile_seq = self.account_profile_seq.wrapping_add(1);
        self.account_avatar_epoch = self.account_avatar_epoch.wrapping_add(1);
        self.cancel_all_queued_art();
        for key in self.account_avatar_keys.drain() {
            self.art.forget_key(&key);
            // No account avatar is written to the disk cache; remove any legacy entry keyed
            // with the current hashed key just in case an older build created one.
            crate::art::forget_disk_art(&key);
        }
        self.art_queue
            .discard_prefix(crate::art::ACCOUNT_AVATAR_PREFIX);
        self.bump_account_profile_revision();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use lyra_core::mock::MockCatalog;
    use lyra_core::{AccountProfile, AccountSubscription, Artwork};

    use crate::app::{AccountUi, Load, Lyra, Saved};
    use crate::backend::Backend;

    fn mock_backend() -> (Arc<MockCatalog>, Backend) {
        let mock = Arc::new(MockCatalog::default());
        let mut be = Backend::mock();
        be.catalog = mock.clone();
        (mock, be)
    }

    fn signed_in(mut app: Lyra) -> Lyra {
        app.sync = true;
        app.boot();
        app.settings.account = AccountUi::SignedIn {
            storefront: "us".into(),
        };
        app
    }

    fn profile() -> AccountProfile {
        AccountProfile {
            display_name: Some("Ada".into()),
            handle: Some("ada".into()),
            subscription: AccountSubscription::Active,
            storefront: Some("it".into()),
            avatar: Some(Artwork {
                url_template: "https://cdn.example/avatar/{w}x{h}cc.jpg".into(),
                width: 640,
                height: 640,
                ..Artwork::default()
            }),
        }
    }

    #[test]
    fn profile_hydrates_real_fields_and_distinguishes_missing_partial_and_failure() {
        let (mock, be) = mock_backend();
        mock.set_account_profile(profile());
        let mut app = signed_in(Lyra::new(be, Saved::default()));
        app.load_account_profile();
        let ready = app.account_profile.ready().expect("profile ready");
        assert_eq!(ready.display_name.as_deref(), Some("Ada"));
        assert_eq!(ready.handle.as_deref(), Some("ada"));
        assert_eq!(ready.subscription, AccountSubscription::Active);
        assert_eq!(ready.storefront.as_deref(), Some("it"));
        assert!(ready.avatar.is_some());

        // Partial profile stays Ready with missing fields instead of being called inactive.
        mock.set_account_profile(AccountProfile {
            display_name: None,
            handle: None,
            subscription: AccountSubscription::Unknown,
            storefront: None,
            avatar: None,
        });
        app.account_profile = Load::Idle;
        app.load_account_profile();
        let partial = app.account_profile.ready().unwrap();
        assert_eq!(partial.display_name, None);
        assert_eq!(partial.subscription, AccountSubscription::Unknown);
        assert!(partial.avatar.is_none());

        // Explicit inactive is preserved distinctly.
        mock.set_account_profile(AccountProfile {
            subscription: AccountSubscription::Inactive,
            ..AccountProfile::default()
        });
        app.account_profile = Load::Idle;
        app.load_account_profile();
        assert_eq!(
            app.account_profile.ready().unwrap().subscription,
            AccountSubscription::Inactive
        );

        // Failure yields an honest Failed state and retry can recover.
        mock.set_account_profile_failure(true);
        app.account_profile = Load::Idle;
        app.load_account_profile();
        assert!(matches!(app.account_profile, Load::Failed(_)));
        mock.set_account_profile_failure(false);
        mock.set_account_profile(profile());
        app.load_account_profile();
        assert!(app.account_profile.ready().is_some());
        assert!(
            app.toast.is_none(),
            "startup profile failure is not a toast"
        );
    }

    #[test]
    fn signout_and_account_switch_clear_profile_and_avatar_cache_isolation() {
        let (mock, be) = mock_backend();
        mock.set_account_profile(profile());
        let mut app = signed_in(Lyra::new(be, Saved::default()));
        app.load_account_profile();
        let avatar = app.account_profile.ready().unwrap().avatar.clone().unwrap();
        let key_before = app.account_avatar_key(&avatar);
        app.account_avatar_epoch = 7;
        let older = app.account_avatar_key(&avatar);
        app.account_avatar_keys.insert(older.clone());
        assert_ne!(key_before, older, "keys are namespaced per account epoch");
        assert!(crate::art::is_account_avatar_key(&older));
        assert_ne!(
            older, avatar.url_template,
            "account avatar cache cannot alias ordinary artwork"
        );

        // Stale profile completion after sign-out is ignored by both epoch guards.
        app.defer_spawns = true;
        app.load_account_profile();
        let stale = app.deferred_spawns.remove(0);
        app.sign_out();
        assert!(matches!(app.account_profile, Load::Idle));
        assert!(app.account_avatar_keys.is_empty());
        assert!(app.account_avatar_epoch > 0);
        let younger = app.account_avatar_key(&avatar);
        assert_ne!(younger, key_before);
        app.deferred_spawns.remove(0)(&mut app);
        stale(&mut app);
        assert!(matches!(app.account_profile, Load::Idle));
        assert!(app.account_avatar_keys.is_empty());

        // Account reload clears previous profile/avatar data and loads only for the new session.
        app.defer_spawns = false;
        app.settings.account = AccountUi::SignedIn {
            storefront: "us".into(),
        };
        app.load_account_profile();
        assert!(app.account_profile.ready().is_some());
        app.account_avatar_keys.insert(older);
        mock.set_account_profile_failure(true);
        app.reload_for_account();
        assert!(!matches!(app.account_profile, Load::Ready(_)));
        assert!(app.account_avatar_keys.is_empty());
    }

    #[test]
    fn stale_avatar_completion_cannot_restore_profile_or_cache_after_signout() {
        let (mock, be) = mock_backend();
        mock.set_account_profile(profile());
        let mut app = signed_in(Lyra::new(be, Saved::default()));
        app.load_account_profile();
        let avatar = app.account_profile.ready().unwrap().avatar.clone().unwrap();
        let old_key = app.account_avatar_key(&avatar);
        assert!(app.art.claim(&old_key, crate::art::SMALL));
        app.account_avatar_keys.insert(old_key.clone());
        // Simulate a completion already queued and another still in flight when sign-out runs.
        app.art_queue.push(old_key.clone(), crate::art::SMALL, None);
        app.sign_out();
        assert!(app.account_avatar_keys.is_empty());
        assert!(app.art.get_key(&old_key).is_none());
        assert!(
            !app.push_art_completion(old_key.clone(), crate::art::SMALL, None),
            "late account-avatar worker result is rejected after sign-out"
        );
        assert!(!app.drain_art());
        assert!(app.art.get_key(&old_key).is_none());

        // The next account/profile load gets a fresh monotonic avatar generation even when the
        // URL is identical, so a stale completion can never alias the new account's avatar.
        app.settings.account = AccountUi::SignedIn {
            storefront: "us".into(),
        };
        app.load_account_profile();
        let new_key = app.account_avatar_key(&avatar);
        assert_ne!(old_key, new_key);
        app.account_avatar_keys.insert(new_key.clone());
        assert!(!app.push_art_completion(old_key, crate::art::SMALL, None));
        assert!(app.push_art_completion(new_key, crate::art::SMALL, None));
        assert!(app.drain_art());
    }

    #[test]
    fn offline_and_signed_out_sessions_do_not_fetch_profile_and_cached_keys_forget() {
        let (mock, be) = mock_backend();
        mock.set_account_profile(profile());
        let mut app = Lyra::new(be, Saved::default());
        app.sync = true;
        app.boot();
        assert!(matches!(app.account_profile, Load::Idle));
        app.load_account_profile();
        assert!(matches!(app.account_profile, Load::Idle), "signed out");

        app.settings.account = AccountUi::SignedIn {
            storefront: "us".into(),
        };
        app.offline_mode = true;
        app.load_account_profile();
        assert!(matches!(app.account_profile, Load::Idle | Load::Loading));
        app.offline_mode = false;
        app.load_account_profile();
        assert!(app.account_profile.ready().is_some());

        // A cached avatar key can be explicitly forgotten from the shared art cache.
        let avatar = app.account_profile.ready().unwrap().avatar.clone().unwrap();
        let key = app.account_avatar_key(&avatar);
        assert!(app.art.claim(&key, crate::art::SMALL));
        assert!(app.art.forget_key(&key));
        assert!(app.art.get_key(&key).is_none());
    }
}
