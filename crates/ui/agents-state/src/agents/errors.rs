//! Display text of the errors and messages of the `agents` crate, which has no i18n.

use app_base::ui_locale::tr;

use crate::notice::errors::with_error;

pub fn describe_invocation(error: &agents::InvocationError) -> String {
    use agents::InvocationError;
    match error {
        InvocationError::EmptyCommand => tr("errors.invocation.empty_command"),
        InvocationError::UnknownPlaceholder(_) => error.to_string(),
        InvocationError::McpConfig(detail) => with_error("errors.invocation.mcp_config", detail),
        InvocationError::CannotResume => tr("errors.invocation.cannot_resume"),
        InvocationError::InvalidSessionId => tr("errors.invocation.invalid_session_id"),
    }
}

#[cfg(test)]
mod tests {
    use crate::notice::errors::localize_agent_message;

    #[test]
    fn agent_messages_keep_their_english_text() {
        for message in [
            "cannot attach to the process pipes",
            "cannot start claude: no such file",
            "exited with code 2",
            "choose a model first",
            "send failed: broken pipe",
            "something unknown",
        ] {
            assert_eq!(localize_agent_message(message), message);
        }
    }
}
