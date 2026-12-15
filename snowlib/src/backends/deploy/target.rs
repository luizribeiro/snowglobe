//! SSH deployment target configuration

/// SSH deployment target
///
/// Represents the connection information needed to deploy to a remote host via SSH.
#[derive(Debug, Clone)]
pub struct DeployTarget {
    /// Optional SSH user. If None, SSH will use default behavior (SSH config or current user)
    pub user: Option<String>,
    pub hostname: String,
    pub port: Option<u16>,
}

impl DeployTarget {
    /// Create a new DeployTarget with just a hostname
    pub fn new(hostname: impl Into<String>) -> Self {
        Self {
            user: None,
            hostname: hostname.into(),
            port: None,
        }
    }

    /// Create a new DeployTarget with user and hostname
    pub fn with_user(user: impl Into<String>, hostname: impl Into<String>) -> Self {
        Self {
            user: Some(user.into()),
            hostname: hostname.into(),
            port: None,
        }
    }

    /// The SSH destination as `user@hostname` or just `hostname` when no user is set.
    pub fn ssh_destination(&self) -> String {
        self.ssh_destination_as(None)
    }

    /// The SSH destination as `user`, or as the target's own user without one
    pub fn ssh_destination_as(&self, user: Option<&str>) -> String {
        match user.or(self.user.as_deref()) {
            Some(user) => format!("{}@{}", user, self.hostname),
            None => self.hostname.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ssh_destination_with_user() {
        let target = DeployTarget {
            user: Some("deploy".to_string()),
            hostname: "hedgehog.example.com".to_string(),
            port: None,
        };
        assert_eq!(target.ssh_destination(), "deploy@hedgehog.example.com");
    }

    #[test]
    fn test_ssh_destination_without_user() {
        let target = DeployTarget {
            user: None,
            hostname: "hedgehog.example.com".to_string(),
            port: None,
        };
        assert_eq!(target.ssh_destination(), "hedgehog.example.com");
    }

    #[test]
    fn test_ssh_destination_as_a_user_overrides_the_targets_own() {
        let target = DeployTarget::with_user("root", "hedgehog.example.com");
        assert_eq!(
            target.ssh_destination_as(Some("deploy")),
            "deploy@hedgehog.example.com"
        );
    }

    #[test]
    fn test_ssh_destination_as_no_user_keeps_the_targets_own() {
        let target = DeployTarget::with_user("root", "hedgehog.example.com");
        assert_eq!(target.ssh_destination_as(None), "root@hedgehog.example.com");
    }

    #[test]
    fn test_ssh_destination_as_no_user_leaves_it_to_ssh() {
        let target = DeployTarget::new("hedgehog.example.com");
        assert_eq!(target.ssh_destination_as(None), "hedgehog.example.com");
    }
}
