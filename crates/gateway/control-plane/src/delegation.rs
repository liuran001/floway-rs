//! Accounts under other accounts, as administrators manage them, and what
//! follows for those below when one is disabled. Of this server only.

use std::collections::HashMap;

use axum::extract::State;
use axum::http::StatusCode;
use floway_gateway_access_control::AccessPrincipal;
use floway_gateway_repo::Ctx;
use floway_gateway_repo::delegation::{GroupOwner, Hold, InvitationGrant, MAX_LINE, Sponsorship};
use floway_gateway_repo::invitation_codes::InvitationCode;
use floway_gateway_repo::users::User;
use serde::{Deserialize, Serialize};

use crate::access_control::check_principal;
use crate::http::{Answer, Body, Fault, Params, Service, bad_request, checked, done, not_found, ok, refused};
use crate::impact::Impact;
use crate::schemas;

pub fn is_enabled(user: &User) -> bool {
    user.enabled != Some(false)
}

/// Ends what a disabled account has open. The answer is the keys whose requests
/// are followed no longer, for `Dumps::close` once this is stored.
pub fn sign_out(repo: Ctx<'_>, user_id: i64) -> anyhow::Result<Vec<String>> {
    repo.sessions().delete_by_user_id(user_id)?;
    let keys = repo.api_keys().list_by_user_id(user_id)?;
    Ok(keys.into_iter().map(|key| key.id).collect())
}

fn set_hold(repo: Ctx<'_>, user_id: i64, hold: Hold) -> anyhow::Result<()> {
    match repo.delegation().sponsorship(user_id)? {
        Some(sponsorship) if sponsorship.hold != hold => {
            repo.delegation().save_sponsorship(&Sponsorship { hold, ..sponsorship })
        }
        _ => Ok(()),
    }
}

/// After `user_id` was disabled or deleted: disables those below it.
pub fn suspend_below(repo: Ctx<'_>, user_id: i64) -> anyhow::Result<Vec<String>> {
    let mut keys = Vec::new();
    for id in repo.delegation().directly_below(user_id)? {
        let user = repo.users().get_by_id(id)?;
        if let Some(user) = user.filter(is_enabled) {
            repo.users().save(
                &User {
                    enabled: Some(false),
                    ..user
                },
                None,
            )?;
            set_hold(repo, id, Hold::WithSponsor)?;
            keys.extend(sign_out(repo, id)?);
        }
        keys.extend(suspend_below(repo, id)?);
    }
    Ok(keys)
}

/// After `user_id` was enabled: enables those that were disabled along with it.
pub fn resume_below(repo: Ctx<'_>, user_id: i64) -> anyhow::Result<()> {
    for id in repo.delegation().directly_below(user_id)? {
        let sponsorship = repo.delegation().sponsorship(id)?;
        if sponsorship.is_some_and(|sponsorship| sponsorship.hold == Hold::WithSponsor) {
            enable(repo, id)?;
        }
    }
    Ok(())
}

fn enable(repo: Ctx<'_>, user_id: i64) -> anyhow::Result<()> {
    if let Some(user) = repo.users().get_by_id(user_id)? {
        repo.users().save(
            &User {
                enabled: Some(true),
                ..user
            },
            None,
        )?;
    }
    resumed(repo, user_id)
}

/// After the account itself was stored as enabled.
pub fn resumed(repo: Ctx<'_>, user_id: i64) -> anyhow::Result<()> {
    set_hold(repo, user_id, Hold::None)?;
    resume_below(repo, user_id)
}

/// After an administrator, or with `Hold::ByAbove` an account above it, stored
/// the account as disabled.
pub fn suspended(repo: Ctx<'_>, user_id: i64, hold: Hold) -> anyhow::Result<Vec<String>> {
    set_hold(repo, user_id, hold)?;
    let mut keys = sign_out(repo, user_id)?;
    keys.extend(suspend_below(repo, user_id)?);
    Ok(keys)
}

/// Whether the account that `user_id` is under is disabled or gone, so that
/// `user_id` cannot be enabled by itself.
pub fn is_held_back(repo: Ctx<'_>, user_id: i64) -> anyhow::Result<bool> {
    let Some(sponsorship) = repo.delegation().sponsorship(user_id)? else {
        return Ok(false);
    };
    let sponsor = repo.users().get_by_id(sponsorship.sponsor_id)?;
    Ok(!sponsor.is_some_and(|sponsor| is_enabled(&sponsor)))
}

/// Whether the account that made a code still offers it. An administrator
/// always does.
pub fn is_offered(repo: Ctx<'_>, code: &InvitationCode) -> anyhow::Result<bool> {
    let Some(owner) = code.created_by else {
        return Ok(true);
    };
    let delegation = repo.delegation();
    let is_there = repo.users().get_by_id(owner)?.is_some_and(|user| is_enabled(&user));
    let Some(allowance) = delegation.allowance(owner)?.filter(|_| is_there) else {
        return Ok(false);
    };
    let is_used_up = allowance.max_uses.is_some_and(|max_uses| code.use_count >= max_uses);
    let members = delegation.directly_below(owner)?.len() as i64;
    let is_full = allowance.max_members.is_some_and(|max_members| members >= max_members);
    if is_used_up || is_full || !has_room_below(repo, owner)? {
        return Ok(false);
    }
    match code.group_id {
        Some(group_id) => {
            let group = delegation.group_owner(group_id)?;
            Ok(group.is_some_and(|group| group.owner_id == owner))
        }
        None => Ok(true),
    }
}

/// Whether the line of `user_id` may go on below it.
pub fn has_room_below(repo: Ctx<'_>, user_id: i64) -> anyhow::Result<bool> {
    // Those above, the account itself, and the one below.
    Ok(repo.delegation().above(user_id)?.len() + 2 <= MAX_LINE)
}

/// How many accounts stand in the longest line that starts with `user_id`.
fn height(repo: Ctx<'_>, user_id: i64) -> anyhow::Result<usize> {
    let mut highest = 0;
    for id in repo.delegation().directly_below(user_id)? {
        highest = highest.max(height(repo, id)?);
    }
    Ok(highest + 1)
}

/// Puts an account, with all below it, under another one or under nobody.
fn set_sponsor(repo: Ctx<'_>, user: &User, sponsor_id: Option<i64>) -> Result<(), Fault> {
    let delegation = repo.delegation();
    let known = delegation.sponsorship(user.id)?;
    if known.as_ref().map(|known| known.sponsor_id) == sponsor_id {
        return Ok(());
    }
    match sponsor_id {
        None => delegation.delete_sponsorship(user.id)?,
        Some(sponsor_id) => {
            if user.is_admin {
                return Err(bad_request("An administrator is under no other account."));
            }
            let sponsor = repo.users().get_by_id(sponsor_id)?;
            if !sponsor.is_some_and(|sponsor| is_enabled(&sponsor)) {
                return Err(bad_request("The account to move to is unknown or disabled."));
            }
            let above = delegation.above(sponsor_id)?;
            if sponsor_id == user.id || above.contains(&user.id) {
                return Err(bad_request("An account cannot be under itself."));
            }
            if above.len() + 1 + height(repo, user.id)? > MAX_LINE {
                return Err(bad_request(format!(
                    "No more than {MAX_LINE} accounts may be in one line."
                )));
            }
            delegation.save_sponsorship(&Sponsorship {
                user_id: user.id,
                sponsor_id,
                hold: known.as_ref().map(|known| known.hold).unwrap_or_default(),
                // It was the word of the former one.
                limit: None,
                created_at: known
                    .as_ref()
                    .map_or_else(|| repo.now_iso(), |known| known.created_at.clone()),
            })?;
        }
    }
    delegation.leave_groups_of_others(user.id)?;
    if known.is_some_and(|known| known.hold == Hold::WithSponsor) {
        enable(repo, user.id)?;
    }
    Ok(())
}

/// The account that one is under, as administrators see it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SponsorWire {
    id: i64,
    /// Also of one that was deleted.
    username: String,
    deleted: bool,
    #[serde(flatten)]
    sponsorship: Sponsorship,
}

/// By the ids of those who are under another one.
pub fn sponsors(repo: Ctx<'_>) -> anyhow::Result<HashMap<i64, SponsorWire>> {
    let sponsorships = repo.delegation().sponsorships()?;
    if sponsorships.is_empty() {
        return Ok(HashMap::new());
    }
    let users = repo.users().list_including_deleted()?;
    let wire = |sponsorship: Sponsorship| {
        let sponsor = users.iter().find(|user| user.id == sponsorship.sponsor_id)?;
        let wire = SponsorWire {
            id: sponsor.id,
            username: sponsor.username.clone(),
            deleted: sponsor.deleted_at.is_some(),
            sponsorship,
        };
        Some((wire.sponsorship.user_id, wire))
    };
    Ok(sponsorships.into_iter().filter_map(wire).collect())
}

// --- Routes of administrators ---

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveBody {
    sponsor_id: Option<i64>,
}

/// What an administrator allows; whom, the path says.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrantBody {
    allowed: bool,
    max_codes: Option<i64>,
    max_uses: Option<i64>,
    max_members: Option<i64>,
    #[serde(default)]
    passes_on: bool,
}

checked! {
    MoveBody: schemas::move_user_body(),
    GrantBody: schemas::invitation_grant_body(),
}

fn user_id(params: &Params) -> Result<i64, Fault> {
    params.id("id").ok_or_else(|| bad_request("Invalid user ID"))
}

pub async fn put_sponsor(
    State(control_plane): Service,
    params: Params,
    impact: Impact,
    Body(MoveBody { sponsor_id }): Body<MoveBody>,
) -> Answer {
    let id = user_id(&params)?;
    let moved = control_plane.call(move |repo| {
        impact.watch(repo, || {
            let user = repo.users().get_by_id(id)?.ok_or_else(|| not_found("User not found"))?;
            set_sponsor(repo, &user, sponsor_id)
        })
    });
    moved.await?;
    done()
}

/// Moves those directly under an account, which may be a deleted one, and the
/// groups it keeps for them. Those who come to be under nobody leave these.
pub async fn move_members(
    State(control_plane): Service,
    params: Params,
    impact: Impact,
    Body(MoveBody { sponsor_id }): Body<MoveBody>,
) -> Answer {
    let id = user_id(&params)?;
    let moved = control_plane.call(move |repo| {
        impact.watch(repo, || {
            let delegation = repo.delegation();
            if let Some(owner_id) = sponsor_id {
                for owner in delegation
                    .group_owners()?
                    .into_iter()
                    .filter(|owner| owner.owner_id == id)
                {
                    delegation.save_group_owner(&GroupOwner { owner_id, ..owner })?;
                }
            }
            for member in delegation.directly_below(id)? {
                if let Some(user) = repo.users().get_by_id(member)? {
                    set_sponsor(repo, &user, sponsor_id)?;
                }
            }
            Ok(())
        })
    });
    moved.await?;
    done()
}

fn grant_principal(params: &Params) -> Result<AccessPrincipal, Fault> {
    match (params.get("kind"), params.id("id")) {
        ("user", Some(id)) => Ok(AccessPrincipal::User { id }),
        ("group", Some(id)) => Ok(AccessPrincipal::Group { id }),
        _ => Err(bad_request("Invalid user or group ID")),
    }
}

pub async fn list_grants(State(control_plane): Service) -> Answer {
    ok(&control_plane.call(|repo| Ok(repo.delegation().grants()?)).await?)
}

pub async fn put_grant(
    State(control_plane): Service,
    params: Params,
    impact: Impact,
    Body(body): Body<GrantBody>,
) -> Answer {
    let principal = grant_principal(&params)?;
    let grant = control_plane.call(move |repo| {
        impact.watch(repo, || {
            check_principal(repo, &principal)?;
            let grant = InvitationGrant {
                principal,
                allowed: body.allowed,
                max_codes: body.max_codes,
                max_uses: body.max_uses,
                max_members: body.max_members,
                passes_on: body.passes_on,
            };
            repo.delegation().save_grant(&grant)?;
            Ok(grant)
        })
    });
    ok(&grant.await?)
}

pub async fn delete_grant(State(control_plane): Service, params: Params, impact: Impact) -> Answer {
    let principal = grant_principal(&params)?;
    let deleted = control_plane.call(move |repo| {
        impact.watch(repo, || match repo.delegation().delete_grant(&principal)? {
            true => Ok(()),
            false => Err(refused(StatusCode::NOT_FOUND, "Invitation right not found")),
        })
    });
    deleted.await?;
    done()
}
