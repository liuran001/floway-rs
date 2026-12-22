//! Maps a transcript's `<domain>.<method>` and JSON arguments onto the Rust
//! repository, and its return value back to JSON.

use floway_gateway_repo::Ctx;
use floway_gateway_repo::api_keys::{ApiKey, ApiKeyUpdate};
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
        "users.createNewUser" => out(ctx.users().create_new_user(&arg::<NewUser>(a, 0))?),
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

        _ => panic!("no dispatch for {call}"),
    }
}
