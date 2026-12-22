//! Maps a transcript's `<domain>.<method>` and JSON arguments onto the Rust
//! repository, and its return value back to JSON.

use floway_gateway_repo::Ctx;
use floway_gateway_repo::api_keys::{ApiKey, ApiKeyUpdate};
use floway_gateway_repo::model_aliases::ModelAliasRecord;
use floway_gateway_repo::proxies::{ProxyDialBackoffPolicy, ProxyPatch};
use floway_gateway_repo::users::{Group, GroupWithMembers, NewUser, User};
use serde_json::Value;

use super::{arg, opt_arg, out};

pub fn dispatch(ctx: Ctx<'_>, call: &str, a: &[Value]) -> anyhow::Result<Value> {
    match call {
        "apiKeys.list" => out(ctx.api_keys().list()?),
        "apiKeys.listIncludingDeleted" => out(ctx.api_keys().list_including_deleted()?),
        "apiKeys.listByUserId" => out(ctx.api_keys().list_by_user_id(arg(a, 0))?),
        "apiKeys.listByUserIdIncludingDeleted" => out(ctx.api_keys().list_by_user_id_including_deleted(arg(a, 0))?),
        "apiKeys.findByRawKey" => out(ctx.api_keys().find_by_raw_key(&arg::<String>(a, 0))?),
        "apiKeys.getById" => out(ctx.api_keys().get_by_id(&arg::<String>(a, 0))?),
        "apiKeys.save" => out(ctx.api_keys().save(&arg::<ApiKey>(a, 0))?),
        "apiKeys.update" => out(ctx
            .api_keys()
            .update(&arg::<String>(a, 0), &arg::<ApiKeyUpdate>(a, 1))?),
        "apiKeys.setLastUsedAt" => out(ctx
            .api_keys()
            .set_last_used_at(&arg::<String>(a, 0), &arg::<String>(a, 1))?),
        "apiKeys.softDelete" => out(ctx.api_keys().soft_delete(&arg::<String>(a, 0))?),
        "apiKeys.softDeleteByUserId" => out(ctx.api_keys().soft_delete_by_user_id(arg(a, 0))?),
        "apiKeys.deleteAll" => out(ctx.api_keys().delete_all()?),

        "users.list" => out(ctx.users().list()?),
        "users.listIncludingDeleted" => out(ctx.users().list_including_deleted()?),
        "users.getById" => out(ctx.users().get_by_id(arg(a, 0))?),
        "users.findByUsername" => out(ctx.users().find_by_username(&arg::<String>(a, 0))?),
        "users.createNewUser" => {
            // TS returns `{ ...template, enabled, id }`: key order follows the
            // caller's template, which a Rust struct does not carry.
            let created = out(ctx.users().create_new_user(&arg::<NewUser>(a, 0))?)?;
            let mut spread = a[0].as_object().cloned().unwrap_or_default();
            spread.insert("enabled".into(), created["enabled"].clone());
            spread.insert("id".into(), created["id"].clone());
            Ok(Value::Object(spread))
        }
        "users.save" => out(ctx
            .users()
            .save(&arg::<User>(a, 0), opt_arg::<Vec<i64>>(a, 1).as_deref())?),
        "users.softDelete" => out(ctx.users().soft_delete(arg(a, 0))?),
        "users.deleteAll" => out(ctx.users().delete_all()?),

        "groups.list" => out(ctx.groups().list()?),
        "groups.listIncludingDeleted" => out(ctx.groups().list_including_deleted()?),
        "groups.getById" => out(ctx.groups().get_by_id(arg(a, 0))?),
        "groups.findByName" => out(ctx.groups().find_by_name(&arg::<String>(a, 0))?),
        "groups.create" => out(ctx.groups().create(&arg::<String>(a, 0), arg(a, 1))?),
        "groups.save" => out(ctx.groups().save(&arg::<Group>(a, 0))?),
        "groups.restore" => out(ctx.groups().restore(&arg::<Vec<GroupWithMembers>>(a, 0))?),
        "groups.softDelete" => out(ctx.groups().soft_delete(arg(a, 0))?),
        "groups.listMemberships" => out(ctx.groups().list_memberships()?),
        "groups.setMember" => out(ctx.groups().set_member(arg(a, 0), arg(a, 1), arg(a, 2))?),
        "groups.replaceUserGroups" => out(ctx.groups().replace_user_groups(arg(a, 0), &arg::<Vec<i64>>(a, 1))?),
        "groups.listMemberIds" => out(ctx.groups().list_member_ids(arg(a, 0))?),
        "groups.listIdsByUserId" => out(ctx.groups().list_ids_by_user_id(arg(a, 0))?),
        "groups.listIdsByUserIds" => out(ctx.groups().list_ids_by_user_ids(&arg::<Vec<i64>>(a, 0))?),
        "groups.replaceMembers" => out(ctx.groups().replace_members(arg(a, 0), &arg::<Vec<i64>>(a, 1))?),
        "groups.deleteMembershipsByUserId" => out(ctx.groups().delete_memberships_by_user_id(arg(a, 0))?),
        "groups.deleteAll" => out(ctx.groups().delete_all()?),

        "accessRecords.list" => out(ctx.access_records().list()?),
        "accessRecords.getById" => out(ctx.access_records().get_by_id(arg(a, 0))?),
        "accessRecords.listByPrincipal" => out(ctx.access_records().list_by_principal(&arg(a, 0))?),
        "accessRecords.listByPrincipals" => out(ctx.access_records().list_by_principals(&arg::<Vec<_>>(a, 0))?),
        "accessRecords.save" => out(ctx.access_records().save(&arg(a, 0))?),
        "accessRecords.replace" => out(ctx.access_records().replace(arg(a, 0), &arg(a, 1))?),
        "accessRecords.reorderModel" => out(ctx.access_records().reorder_model(
            &arg::<String>(a, 0),
            &arg::<Vec<i64>>(a, 1),
            &arg::<Vec<i64>>(a, 2),
        )?),
        "accessRecords.delete" => out(ctx.access_records().delete(arg(a, 0))?),
        "accessRecords.deleteByPrincipal" => out(ctx.access_records().delete_by_principal(&arg(a, 0))?),
        "accessRecords.deleteAll" => out(ctx.access_records().delete_all()?),

        "sessions.getByIdAndTouch" => out(ctx.sessions().get_by_id_and_touch(&arg::<String>(a, 0))?),
        "sessions.create" => out(ctx.sessions().create(arg(a, 0), opt_arg(a, 1).as_ref())?),
        "sessions.deleteById" => out(ctx.sessions().delete_by_id(&arg::<String>(a, 0))?),
        "sessions.deleteByUserId" => out(ctx.sessions().delete_by_user_id(arg(a, 0))?),
        "sessions.deleteByUserIdExcept" => out(ctx
            .sessions()
            .delete_by_user_id_except(arg(a, 0), &arg::<String>(a, 1))?),
        "sessions.deleteAll" => out(ctx.sessions().delete_all()?),

        "oauthIdentities.findByProviderUserId" => out(ctx
            .oauth_identities()
            .find_by_provider_user_id(&arg::<String>(a, 0), &arg::<String>(a, 1))?),
        "oauthIdentities.listByUserId" => out(ctx.oauth_identities().list_by_user_id(arg(a, 0))?),
        "oauthIdentities.listAll" => out(ctx.oauth_identities().list_all()?),
        "oauthIdentities.link" => out(ctx.oauth_identities().link(&arg(a, 0))?),
        "oauthIdentities.upsert" => out(ctx.oauth_identities().upsert(&arg(a, 0))?),
        "oauthIdentities.deleteByUserId" => out(ctx.oauth_identities().delete_by_user_id(arg(a, 0))?),
        "oauthIdentities.deleteAll" => out(ctx.oauth_identities().delete_all()?),
        "oauthStates.create" => out(ctx.oauth_states().create(&arg(a, 0))?),
        "oauthStates.consume" => {
            out(ctx
                .oauth_states()
                .consume(&arg::<String>(a, 0), &arg::<String>(a, 1), &arg::<String>(a, 2))?)
        }
        "oauthStates.deleteExpired" => out(ctx.oauth_states().delete_expired(&arg::<String>(a, 0))?),
        "oauthStates.deleteAll" => out(ctx.oauth_states().delete_all()?),

        "userTotp.get" => out(ctx.user_totp().get(arg(a, 0))?),
        "userTotp.listAll" => out(ctx.user_totp().list_all()?),
        "userTotp.save" => out(ctx.user_totp().save(&arg(a, 0))?),
        "userTotp.delete" => out(ctx.user_totp().delete(arg(a, 0))?),
        "userTotp.deleteAll" => out(ctx.user_totp().delete_all()?),
        "userRecoveryCodes.listByUserId" => out(ctx.user_recovery_codes().list_by_user_id(arg(a, 0))?),
        "userRecoveryCodes.listAll" => out(ctx.user_recovery_codes().list_all()?),
        "userRecoveryCodes.replaceForUser" => out(ctx.user_recovery_codes().replace_for_user(
            arg(a, 0),
            &arg::<Vec<String>>(a, 1),
            &arg::<String>(a, 2),
        )?),
        "userRecoveryCodes.insert" => out(ctx.user_recovery_codes().insert(&arg(a, 0))?),
        "userRecoveryCodes.markUsed" => out(ctx.user_recovery_codes().mark_used(arg(a, 0), &arg::<String>(a, 1))?),
        "userRecoveryCodes.deleteByUserId" => out(ctx.user_recovery_codes().delete_by_user_id(arg(a, 0))?),
        "userRecoveryCodes.deleteAll" => out(ctx.user_recovery_codes().delete_all()?),

        "userPasskeys.listByUserId" => out(ctx.user_passkeys().list_by_user_id(arg(a, 0))?),
        "userPasskeys.findById" => out(ctx.user_passkeys().find_by_id(arg(a, 0))?),
        "userPasskeys.findByCredentialId" => out(ctx.user_passkeys().find_by_credential_id(&arg::<String>(a, 0))?),
        "userPasskeys.create" => out(ctx.user_passkeys().create(&arg(a, 0))?),
        "userPasskeys.upsert" => out(ctx.user_passkeys().upsert(&arg(a, 0))?),
        "userPasskeys.updateCounter" => {
            out(ctx
                .user_passkeys()
                .update_counter(arg(a, 0), arg(a, 1), &arg::<String>(a, 2))?)
        }
        "userPasskeys.deleteById" => out(ctx.user_passkeys().delete_by_id(arg(a, 0), arg(a, 1))?),
        "userPasskeys.deleteByUserId" => out(ctx.user_passkeys().delete_by_user_id(arg(a, 0))?),
        "userPasskeys.listAll" => out(ctx.user_passkeys().list_all()?),
        "userPasskeys.deleteAll" => out(ctx.user_passkeys().delete_all()?),

        "authChallenges.create" => out(ctx.auth_challenges().create(&arg(a, 0))?),
        "authChallenges.get" => {
            out(ctx
                .auth_challenges()
                .get(&arg::<String>(a, 0), &arg::<String>(a, 1), &arg::<String>(a, 2))?)
        }
        "authChallenges.consume" => {
            out(ctx
                .auth_challenges()
                .consume(&arg::<String>(a, 0), &arg::<String>(a, 1), &arg::<String>(a, 2))?)
        }
        "authChallenges.incrementAttempts" => out(ctx.auth_challenges().increment_attempts(&arg::<String>(a, 0))?),
        "authChallenges.delete" => out(ctx.auth_challenges().delete(&arg::<String>(a, 0))?),
        "authChallenges.deleteExpired" => out(ctx.auth_challenges().delete_expired(&arg::<String>(a, 0))?),
        "authChallenges.deleteAll" => out(ctx.auth_challenges().delete_all()?),

        "readUserDirectory" => out(floway_gateway_repo::users::read_user_directory(&ctx)?),

        "userPreferences.get" => out(ctx.user_preferences().get(arg(a, 0))?),
        "userPreferences.save" => out(ctx.user_preferences().save(arg(a, 0), &arg(a, 1))?),
        "userPreferences.listAll" => out(ctx.user_preferences().list_all()?),
        "userPreferences.deleteAll" => out(ctx.user_preferences().delete_all()?),

        "agentSetup.findByToken" => out(ctx.agent_setup().find_by_token(&arg::<String>(a, 0))?),
        "agentSetup.latestByUserId" => out(ctx.agent_setup().latest_by_user_id(arg(a, 0))?),
        "agentSetup.insertForUser" => out(ctx.agent_setup().insert_for_user(&arg(a, 0))?),
        "agentSetup.updateConfiguration" => out(ctx.agent_setup().update_configuration(&arg(a, 0))?),
        "agentSetup.renewLease" => out(ctx.agent_setup().renew_lease(&arg(a, 0))?),

        "siteSettings.get" => out(ctx.site_settings().get()?),
        "siteSettings.save" => out(ctx.site_settings().save(&arg(a, 0))?),
        "clientSettings.get" => out(ctx.client_settings().get(arg(a, 0), &arg::<String>(a, 1))?),
        "clientSettings.getEffectiveLayers" => out(ctx
            .client_settings()
            .get_effective_layers(arg(a, 0), &arg::<String>(a, 1))?),
        "clientSettings.listByScope" => out(ctx
            .client_settings()
            .list_by_scope(arg(a, 0), &arg::<Vec<String>>(a, 1))?),
        "clientSettings.save" => out(ctx
            .client_settings()
            .save(arg(a, 0), &arg::<String>(a, 1), &arg(a, 2))?),
        "clientSettings.listAll" => out(ctx.client_settings().list_all()?),
        "clientSettings.deleteAll" => out(ctx.client_settings().delete_all()?),
        "webSearchConfig.get" => out(ctx.web_search_config().get()?),
        "webSearchConfig.save" => out(ctx.web_search_config().save(&arg(a, 0))?),

        "proxies.list" => out(ctx.proxies().list()?),
        "proxies.getById" => out(ctx.proxies().get_by_id(&arg::<String>(a, 0))?),
        "proxies.insert" => out(ctx.proxies().insert(&arg(a, 0))?),
        "proxies.patch" => out(ctx.proxies().patch(&arg::<String>(a, 0), &arg::<ProxyPatch>(a, 1))?),
        "proxies.delete" => out(ctx.proxies().delete(&arg::<String>(a, 0))?),
        "proxies.deleteAll" => out(ctx.proxies().delete_all()?),
        "proxies.save" => out(ctx.proxies().save(&arg(a, 0))?),
        "proxies.findUpstreamsReferencing" => out(ctx.proxies().find_upstreams_referencing(&arg::<String>(a, 0))?),

        "proxyBackoffs.recordDialFailure" => out(ctx.proxy_backoffs().record_dial_failure(
            &arg::<String>(a, 0),
            &arg::<String>(a, 1),
            &arg::<String>(a, 2),
            arg::<ProxyDialBackoffPolicy>(a, 3),
        )?),
        "proxyBackoffs.recordDialSuccess" => out(ctx
            .proxy_backoffs()
            .record_dial_success(&arg::<String>(a, 0), &arg::<String>(a, 1))?),
        "proxyBackoffs.listForUpstream" => out(ctx.proxy_backoffs().list_for_upstream(&arg::<String>(a, 0))?),
        "proxyBackoffs.listForProxy" => out(ctx.proxy_backoffs().list_for_proxy(&arg::<String>(a, 0))?),
        "proxyBackoffs.listAll" => out(ctx.proxy_backoffs().list_all()?),
        "proxyBackoffs.resetForProxy" => out(ctx.proxy_backoffs().reset_for_proxy(&arg::<String>(a, 0))?),
        "proxyBackoffs.reset" => out(ctx.proxy_backoffs().reset(&arg::<String>(a, 0), &arg::<String>(a, 1))?),

        "modelAliases.list" => out(ctx.model_aliases().list()?),
        "modelAliases.getByName" => out(ctx.model_aliases().get_by_name(&arg::<String>(a, 0))?),
        "modelAliases.getById" => out(ctx.model_aliases().get_by_id(&arg::<String>(a, 0))?),
        "modelAliases.insert" => out(ctx.model_aliases().insert(&arg::<ModelAliasRecord>(a, 0))?),
        "modelAliases.update" => out(ctx.model_aliases().update(&arg::<ModelAliasRecord>(a, 0))?),
        "modelAliases.delete" => out(ctx.model_aliases().delete(&arg::<String>(a, 0))?),
        "modelAliases.deleteAll" => out(ctx.model_aliases().delete_all()?),

        _ => panic!("no dispatch for {call}"),
    }
}
