//! Claude Desktop 账号和供应商页官方卡的对应：建卡、隐藏、删除走官方账号卡的通用逻辑
//! （`services::provider::official_account_cards`），这里只提供账号列表，以及 Desktop 特有的
//! 「使用中」对齐。

use super::{active_account, load_profiles, Paths};
use crate::app_config::AppType;
use crate::database::Database;
use crate::error::AppError;
use crate::mode::{current, operation, state as mode};
use crate::services::provider::official_account_cards::{
    bound_official_account_id, official_account_card_id, OfficialAccountEntry,
};

/// 本机收录的 Desktop 账号，同一个账号存了多份档案时只算一个。
///
/// `None`：档案目录读不出来。这说明不了账号没了，不能据此移动「使用中」。
pub(crate) fn saved_accounts() -> Option<Vec<OfficialAccountEntry>> {
    let paths = Paths::resolve();
    match std::fs::read_dir(&paths.profiles_dir) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(error) => {
            log::warn!("读不到 Claude Desktop 账号档案: {error}");
            return None;
        }
    }
    let mut accounts: Vec<OfficialAccountEntry> = Vec::new();
    for profile in load_profiles(&paths.profiles_dir) {
        if accounts.iter().all(|a| a.id != profile.account_uuid) {
            accounts.push(OfficialAccountEntry {
                login: profile.email.unwrap_or(profile.label),
                id: profile.account_uuid,
            });
        }
    }
    Some(accounts)
}

/// 把「使用中」对齐到 Desktop 现在登着的账号的卡。
///
/// 收录新账号、或用户直接在 Desktop 里换了号之后，指针还停在原来那张卡上：界面说在用 A，
/// Desktop 其实登着 B，而且 A 已经是「使用中」，点不了切换。只移指针、不写文件：两张都是官方卡，
/// Desktop 的配置一样。
///
/// 这些情况不动：路由模式、当前是第三方卡、Desktop 没登录、登着的号没有卡；当前是没绑号的官方卡
/// （沿用 Desktop 的登录）时，只有刚收录完账号（`adopt_unbound`）才移过去。
///
/// 调用方拿着 Claude Desktop 的切换锁。返回指针有没有变。
pub(crate) fn reconcile_current_card(db: &Database, adopt_unbound: bool) -> Result<bool, AppError> {
    let Some(account_id) = active_account(&Paths::resolve()) else {
        return Ok(false);
    };
    let app = AppType::ClaudeDesktop;
    operation::settle(db, app.as_str())?;
    if current::is_proxy(&app) {
        return Ok(false);
    }
    let providers = db.get_provider_rows(&app)?.readable;
    let Some(card) = current::provider_for(db, &app, current::Purpose::Direct)?
        .and_then(|id| providers.get(&id))
    else {
        return Ok(false);
    };
    if !crate::claude_desktop_config::is_official_provider(card) {
        return Ok(false);
    }
    match bound_official_account_id(&app, card) {
        Some(bound) if bound == account_id => return Ok(false),
        None if !adopt_unbound => return Ok(false),
        _ => {}
    }
    let is_target = |card: &&crate::provider::Provider| {
        bound_official_account_id(&app, card).as_deref() == Some(account_id.as_str())
    };
    let Some(target) = providers
        .get(&official_account_card_id(&app, &account_id))
        .filter(is_target)
        .or_else(|| providers.values().find(is_target))
    else {
        return Ok(false);
    };
    operation::commit_target(
        db,
        &crate::live::engine::DeviceStore::for_device(),
        app.as_str(),
        &mode::PendingTarget::pointer(Some(target.id.clone())),
    )?;
    log::info!(
        "[OfficialAccountCards] Claude Desktop 使用中的卡对齐到当前登录账号的 {}",
        target.id
    );
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Provider;
    use crate::services::provider::official_account_cards::sync_app_cards;
    use crate::test_support::TestHome;
    use serde_json::json;
    use serial_test::serial;

    fn sign_in(account: &str) {
        let config = Paths::resolve().config_json();
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(
            config,
            json!({"lastKnownAccountUuid": account, "oauth:tokenCacheV2": "x"}).to_string(),
        )
        .unwrap();
    }

    fn save_profile(label: &str, meta: serde_json::Value) {
        let dir = Paths::resolve().profile_dir(label);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("meta.json"), meta.to_string()).unwrap();
    }

    fn set_current(db: &Database, id: &str) {
        let app = AppType::ClaudeDesktop;
        db.set_current_provider(&app, id).unwrap();
        crate::settings::set_current_provider(&app, Some(id)).unwrap();
    }

    fn current_id(db: &Database) -> Option<String> {
        current::provider_for(db, &AppType::ClaudeDesktop, current::Purpose::Direct).unwrap()
    }

    #[test]
    #[serial]
    fn saved_accounts_lists_each_account_once_with_its_email() {
        let _home = TestHome::new();
        assert_eq!(saved_accounts(), Some(Vec::new()), "no store yet");
        save_profile(
            "a",
            json!({"accountUuid": "uuid-a", "email": "a@example.com"}),
        );
        save_profile("b", json!({"accountUuid": "uuid-b"}));
        save_profile("b-copy", json!({"accountUuid": "uuid-b"}));
        // 正在写、还没有 meta.json 的档案不算
        std::fs::create_dir_all(Paths::resolve().profile_dir("half")).unwrap();
        let entry = |id: &str, login: &str| OfficialAccountEntry {
            id: id.into(),
            login: login.into(),
        };
        assert_eq!(
            saved_accounts(),
            Some(vec![entry("uuid-a", "a@example.com"), entry("uuid-b", "b")])
        );
    }

    #[test]
    #[serial]
    fn current_card_follows_the_account_desktop_is_signed_in_to() {
        let _home = TestHome::new();
        let db = Database::memory().unwrap();
        let app = AppType::ClaudeDesktop;
        db.init_default_official_providers().unwrap();
        let accounts = ["alice", "bob"].map(|id| OfficialAccountEntry {
            id: id.into(),
            login: id.into(),
        });
        assert_eq!(sync_app_cards(&db, &app, &accounts).unwrap(), 2);
        let alice = official_account_card_id(&app, "alice");
        let bob = official_account_card_id(&app, "bob");

        // Desktop 没登录：不动
        set_current(&db, &alice);
        assert!(!reconcile_current_card(&db, true).unwrap());

        // 在 Desktop 里换成了 bob：对齐，再来一次不变
        sign_in("bob");
        assert!(reconcile_current_card(&db, false).unwrap());
        assert_eq!(current_id(&db).as_deref(), Some(bob.as_str()));
        assert!(!reconcile_current_card(&db, false).unwrap());

        // 登着没有卡的号：不动
        sign_in("stranger");
        assert!(!reconcile_current_card(&db, true).unwrap());
        assert_eq!(current_id(&db).as_deref(), Some(bob.as_str()));

        // 没绑号的官方卡是用户自己选的，刚收录完账号才移走
        sign_in("alice");
        set_current(&db, "claude-desktop-official");
        assert!(!reconcile_current_card(&db, false).unwrap());
        assert!(reconcile_current_card(&db, true).unwrap());
        assert_eq!(current_id(&db).as_deref(), Some(alice.as_str()));

        // 第三方卡：Desktop 的配置指着别家，不能只移指针
        let relay = Provider::with_id("relay".into(), "Relay".into(), json!({"env": {}}), None);
        db.save_provider(&app, &relay).unwrap();
        set_current(&db, "relay");
        assert!(!reconcile_current_card(&db, true).unwrap());
        assert_eq!(current_id(&db).as_deref(), Some("relay"));
    }
}
