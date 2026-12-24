- `username.chat_mention` (in `core`) protects Slack and Discord user mentions
  as `custom:username`: the Slack user or enterprise-user ID inside the mention
  markup, a display name after the vertical bar included, and the Discord user
  snowflake. A display name containing another rule-protected value keeps
  that value's own token so later copies stay protected. Username repeats
  inside JSON numbers or keys cause a typed refusal. Channel, group,
  broadcast, role, emoji, slash-command and timestamp markup stays raw.
