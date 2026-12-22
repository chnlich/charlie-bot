//! Whether an operator is present in a Discord place: one of `discord.allowed_users` can see the place's channel. A thread
//! has no permission overwrites of its own, so the check reads the thread's parent channel.

use std::collections::BTreeMap;

use anyhow::{Context, Result};

use crate::platforms::discord::discord_client::{
  ADMINISTRATOR, Channel, DiscordAPIError, DiscordClient, GuildDetail, GuildMember, Overwrite, Role,
};
use crate::platforms::discord::operator_dm::DM_GUILD;

/// The permission bit that lets a member see a channel.
const VIEW_CHANNEL: u64 = 1 << 10;
/// The error code of a request for a user who is not in the guild. A missing guild (10004) is not this code, so it fails.
const UNKNOWN_MEMBER: i64 = 10007;
/// The `type` of a permission overwrite that names a role.
const OVERWRITE_ROLE: i64 = 0;
/// The `type` of a permission overwrite that names a member.
const OVERWRITE_MEMBER: i64 = 1;

/// Whether one of `operators` (the ids of `discord.allowed_users`) is in `guild_id` and can see `parent_channel_id`. An
/// operator who is not in the guild is skipped; any other failed read is an error.
pub(crate) async fn operator_present(
  client: &DiscordClient,
  guild_id: &str,
  parent_channel_id: &str,
  operators: &BTreeMap<String, String>,
) -> Result<bool> {
  // A DM is present only as the operator's own DM (`is_operator_dm`), never through a guild's members.
  if guild_id == DM_GUILD {
    return Ok(false);
  }
  let guild = client.get_guild(guild_id).await?;
  let roles = client.get_guild_roles(guild_id).await?;
  let channel = client.get_channel(parent_channel_id).await?;
  for operator in operators.keys() {
    let member = match client.get_guild_member(guild_id, operator).await {
      Ok(member) => member,
      Err(error) if is_unknown_member(&error) => continue,
      Err(error) => return Err(error),
    };
    if can_view(&guild, &roles, &channel, operator, &member)? {
      return Ok(true);
    }
  }
  Ok(false)
}

/// Whether a failed call answered that the user is not a member of the guild.
fn is_unknown_member(error: &anyhow::Error) -> bool {
  error.downcast_ref::<DiscordAPIError>().is_some_and(|error| error.code == Some(UNKNOWN_MEMBER))
}

/// Whether `user`, a member of the guild, sees the channel: the guild owner does; so does a member holding
/// `ADMINISTRATOR`; any other member sees it when its channel permissions grant `VIEW_CHANNEL`.
fn can_view(
  guild: &GuildDetail,
  roles: &[Role],
  channel: &Channel,
  user: &str,
  member: &GuildMember,
) -> Result<bool> {
  if guild.owner_id == user {
    return Ok(true);
  }
  let mut base = 0;
  for role in roles {
    if role.id == guild.id || member.roles.contains(&role.id) {
      base |= bits(&role.permissions)?;
    }
  }
  if base & ADMINISTRATOR != 0 {
    return Ok(true);
  }
  let overwrites = &channel.permission_overwrites;
  let mut perms = base;
  for overwrite in
    overwrites.iter().filter(|overwrite| is_role(overwrite) && overwrite.id == guild.id)
  {
    perms = apply(perms, overwrite)?;
  }
  let (mut allow, mut deny) = (0, 0);
  for overwrite in
    overwrites.iter().filter(|overwrite| is_role(overwrite) && member.roles.contains(&overwrite.id))
  {
    allow |= bits(&overwrite.allow)?;
    deny |= bits(&overwrite.deny)?;
  }
  perms = (perms & !deny) | allow;
  for overwrite in
    overwrites.iter().filter(|overwrite| overwrite.kind == OVERWRITE_MEMBER && overwrite.id == user)
  {
    perms = apply(perms, overwrite)?;
  }
  Ok(perms & VIEW_CHANNEL != 0)
}

fn is_role(overwrite: &Overwrite) -> bool {
  overwrite.kind == OVERWRITE_ROLE
}

/// The permissions after one overwrite: its denies cleared, then its allows set.
fn apply(perms: u64, overwrite: &Overwrite) -> Result<u64> {
  Ok((perms & !bits(&overwrite.deny)?) | bits(&overwrite.allow)?)
}

/// A permission bitfield as Discord writes it, a decimal string.
fn bits(value: &str) -> Result<u64> {
  value
    .parse::<u64>()
    .with_context(|| format!("the Discord permission bitfield {value} is not a number"))
}

#[cfg(test)]
mod tests {
  use super::*;

  const GUILD: &str = "G1";
  const OWNER: &str = "U_OWNER";
  const OPERATOR: &str = "U_OPERATOR";
  const VIEW: u64 = VIEW_CHANNEL;
  const SEND: u64 = 1 << 11;

  fn guild() -> GuildDetail {
    GuildDetail { id: GUILD.to_string(), owner_id: OWNER.to_string() }
  }

  /// The `@everyone` role with `everyone` bits, and a role `ops` with `ops` bits that the operator holds.
  fn roles(everyone: u64, ops: u64) -> Vec<Role> {
    vec![
      Role { id: GUILD.to_string(), permissions: everyone.to_string() },
      Role { id: "R_OPS".to_string(), permissions: ops.to_string() },
    ]
  }

  fn member() -> GuildMember {
    GuildMember { roles: vec!["R_OPS".to_string()] }
  }

  fn channel(overwrites: Vec<Overwrite>) -> Channel {
    Channel {
      id: "C1".to_string(),
      kind: 0,
      name: None,
      parent_id: None,
      permission_overwrites: overwrites,
    }
  }

  fn overwrite(id: &str, kind: i64, allow: u64, deny: u64) -> Overwrite {
    Overwrite { id: id.to_string(), kind, allow: allow.to_string(), deny: deny.to_string() }
  }

  #[test]
  fn an_operator_with_view_channel_from_its_role_sees_the_channel() {
    assert!(can_view(&guild(), &roles(0, VIEW), &channel(vec![]), OPERATOR, &member()).unwrap());
  }

  #[test]
  fn an_operator_without_view_channel_and_no_overwrite_does_not_see_the_channel() {
    assert!(!can_view(&guild(), &roles(SEND, 0), &channel(vec![]), OPERATOR, &member()).unwrap());
  }

  #[test]
  fn a_role_overwrite_that_allows_view_channel_grants_it_past_a_denying_everyone() {
    let overwrites =
      vec![overwrite(GUILD, OVERWRITE_ROLE, 0, VIEW), overwrite("R_OPS", OVERWRITE_ROLE, VIEW, 0)];
    assert!(can_view(&guild(), &roles(0, 0), &channel(overwrites), OPERATOR, &member()).unwrap());
  }

  #[test]
  fn a_member_overwrite_that_denies_view_channel_hides_it_despite_the_role() {
    let overwrites = vec![overwrite(OPERATOR, OVERWRITE_MEMBER, 0, VIEW)];
    assert!(
      !can_view(&guild(), &roles(0, VIEW), &channel(overwrites), OPERATOR, &member()).unwrap()
    );
  }

  #[test]
  fn administrator_and_the_guild_owner_see_every_channel() {
    assert!(
      can_view(&guild(), &roles(0, ADMINISTRATOR), &channel(vec![]), OPERATOR, &member()).unwrap()
    );
    let owner = GuildMember { roles: vec![] };
    assert!(can_view(&guild(), &roles(0, 0), &channel(vec![]), OWNER, &owner).unwrap());
  }

  #[test]
  fn a_permission_bitfield_that_is_not_a_number_fails_loud() {
    let broken = vec![Role { id: GUILD.to_string(), permissions: "many".to_string() }];
    assert!(can_view(&guild(), &broken, &channel(vec![]), OPERATOR, &member()).is_err());
  }

  #[test]
  fn only_code_10007_marks_a_user_as_not_in_the_guild() {
    let not_member = anyhow::Error::from(DiscordAPIError {
      method: "GET".to_string(),
      path: "/guilds/G1/members/U1".to_string(),
      status: 404,
      code: Some(UNKNOWN_MEMBER),
      message: "Unknown Member".to_string(),
    });
    assert!(is_unknown_member(&not_member));
    let unknown_guild = anyhow::Error::from(DiscordAPIError {
      method: "GET".to_string(),
      path: "/guilds/G1/members/U1".to_string(),
      status: 404,
      code: Some(10004),
      message: "Unknown Guild".to_string(),
    });
    assert!(!is_unknown_member(&unknown_guild), "an unknown guild fails the check instead");
  }
}
