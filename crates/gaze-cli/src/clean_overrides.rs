use std::path::PathBuf;

use gaze::{Policy, SessionScope};

#[derive(Debug, Clone, Default)]
pub struct CleanOverrides {
    pub session_scope: Option<SessionScope>,
    pub ner_model_dir: Option<PathBuf>,
    pub ner_locale: Option<String>,
    pub rulepack_bundled: Option<Vec<String>>,
    pub rulepack_paths: Vec<PathBuf>,
    pub auto_activate_locale_gated: bool,
}

impl CleanOverrides {
    pub fn apply_to(&self, policy: &Policy) -> Policy {
        let mut resolved = policy.clone();
        if let Some(scope) = &self.session_scope {
            resolved.session.scope.clone_from(scope);
        }
        if let Some(dir) = &self.ner_model_dir {
            resolved.ner.get_or_insert_default().model_dir = Some(dir.clone());
        }
        if let Some(locale) = &self.ner_locale {
            resolved.ner.get_or_insert_default().locale = Some(locale.clone());
        }
        if let Some(bundled) = &self.rulepack_bundled {
            resolved.rulepacks.bundled.clone_from(bundled);
        }
        if !self.rulepack_paths.is_empty() {
            resolved.rulepacks.paths.clone_from(&self.rulepack_paths);
        }
        resolved.rulepacks.auto_activate_locale_gated |= self.auto_activate_locale_gated;
        resolved
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gaze::{Action, NerPolicy, RuleSpec, RulepackPolicy, SessionPolicy};

    fn policy() -> Policy {
        let mut session = SessionPolicy::default();
        session.scope = SessionScope::Conversation;

        let mut ner = NerPolicy::default();
        ner.model_dir = Some(PathBuf::from("/policy/model"));
        ner.locale = Some("de-DE".to_string());
        ner.threshold = 0.7;

        let mut rulepacks = RulepackPolicy::default();
        rulepacks.bundled = vec!["locale-de".to_string()];
        rulepacks.paths = vec![PathBuf::from("/policy/rulepack.toml")];

        let mut policy = Policy::default();
        policy.session = session;
        policy.rules = vec![RuleSpec::Default {
            action: Action::Preserve,
        }];
        policy.ner = Some(ner);
        policy.rulepacks = rulepacks;
        policy
    }

    #[test]
    fn partial_overrides_keep_unrelated_policy_settings() {
        let mut base = policy();
        base.rulepacks.auto_activate_locale_gated = true;
        let cli = CleanOverrides {
            ner_locale: Some("en-GB".into()),
            rulepack_bundled: Some(vec![]),
            ..Default::default()
        };
        let mut expected = base.clone();
        expected.ner.as_mut().unwrap().locale = Some("en-GB".into());
        expected.rulepacks.bundled.clear();
        assert_eq!(cli.apply_to(&base), expected);
    }

    #[test]
    fn session_scope_resolves_cli_policy_then_default() {
        let policy = policy();
        let cli = CleanOverrides {
            session_scope: Some(SessionScope::Ephemeral),
            ..Default::default()
        };
        assert_eq!(cli.apply_to(&policy).session.scope, SessionScope::Ephemeral);
        assert_eq!(
            CleanOverrides::default().apply_to(&policy).session.scope,
            SessionScope::Conversation
        );
    }

    #[test]
    fn ner_model_dir_resolves_cli_policy_then_absent_default() {
        let policy = policy();
        let cli = CleanOverrides {
            ner_model_dir: Some(PathBuf::from("/cli/model")),
            ..Default::default()
        };
        assert_eq!(
            cli.apply_to(&policy)
                .ner
                .as_ref()
                .and_then(|ner| ner.model_dir.as_deref()),
            Some(std::path::Path::new("/cli/model"))
        );
        assert_eq!(
            CleanOverrides::default()
                .apply_to(&policy)
                .ner
                .as_ref()
                .and_then(|ner| ner.model_dir.as_deref()),
            Some(std::path::Path::new("/policy/model"))
        );

        let mut no_ner_policy = policy;
        no_ner_policy.ner = None;
        assert!(
            CleanOverrides::default()
                .apply_to(&no_ner_policy)
                .ner
                .is_none(),
            "absent NER defaults must not register a detector"
        );
    }

    #[test]
    fn ner_locale_resolves_cli_policy_then_absent_default() {
        let policy = policy();
        let cli = CleanOverrides {
            ner_locale: Some("en-US".to_string()),
            ..Default::default()
        };
        assert_eq!(
            cli.apply_to(&policy)
                .ner
                .as_ref()
                .and_then(|ner| ner.locale.as_deref()),
            Some("en-US")
        );
        assert_eq!(
            CleanOverrides::default()
                .apply_to(&policy)
                .ner
                .as_ref()
                .and_then(|ner| ner.locale.as_deref()),
            Some("de-DE")
        );

        let mut no_ner_policy = policy;
        no_ner_policy.ner = None;
        assert!(
            CleanOverrides::default()
                .apply_to(&no_ner_policy)
                .ner
                .is_none(),
            "absent NER defaults must not register a detector"
        );
    }

    #[test]
    fn bundled_rulepacks_resolve_cli_policy_then_default() {
        let policy = policy();
        let cli = CleanOverrides {
            rulepack_bundled: Some(vec!["core".to_string(), "locale-en".to_string()]),
            ..Default::default()
        };
        assert_eq!(
            cli.apply_to(&policy).rulepacks.bundled,
            vec!["core", "locale-en"]
        );
        assert_eq!(
            CleanOverrides::default()
                .apply_to(&policy)
                .rulepacks
                .bundled,
            vec!["locale-de"]
        );
    }

    #[test]
    fn rulepack_paths_resolve_cli_policy_then_default() {
        let policy = policy();
        let cli = CleanOverrides {
            rulepack_paths: vec![PathBuf::from("/cli/rulepack.toml")],
            ..Default::default()
        };
        assert_eq!(
            cli.apply_to(&policy).rulepacks.paths,
            vec![PathBuf::from("/cli/rulepack.toml")]
        );
        assert_eq!(
            CleanOverrides::default().apply_to(&policy).rulepacks.paths,
            vec![PathBuf::from("/policy/rulepack.toml")]
        );
    }
}
