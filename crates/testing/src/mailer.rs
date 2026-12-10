//! Test-mode mailer capture sink for Rume.

use std::sync::{Arc, Mutex, RwLock};

use rume_messaging::mailer::{BoxFuture, EmailMessage, Mailer, MailerError, TemplateRenderer};

/// In-memory [`Mailer`] test double capturing outgoing [`EmailMessage`]s for assertions.
#[derive(Clone)]
pub struct TestMailer {
    sent: Arc<RwLock<Vec<EmailMessage>>>,
    templates: Option<Arc<TemplateRenderer>>,
    fail_next: Arc<Mutex<Option<MailerError>>>,
}

impl std::fmt::Debug for TestMailer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestMailer")
            .field("sent_count", &self.sent().len())
            .field("has_templates", &self.templates.is_some())
            .finish()
    }
}

impl Default for TestMailer {
    fn default() -> Self {
        Self {
            sent: Arc::new(RwLock::new(Vec::new())),
            templates: None,
            fail_next: Arc::new(Mutex::new(None)),
        }
    }
}

impl TestMailer {
    /// Creates a new empty [`TestMailer`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Renders `send_template` through `templates` so template bugs fail tests.
    pub fn with_templates(mut self, templates: TemplateRenderer) -> Self {
        self.templates = Some(Arc::new(templates));
        self
    }

    /// Makes the next send fail with `err`.
    pub fn fail_next(&self, err: MailerError) {
        *self.fail_next.lock().unwrap() = Some(err);
    }

    /// Returns a snapshot of all captured [`EmailMessage`]s.
    pub fn sent(&self) -> Vec<EmailMessage> {
        self.sent.read().map(|g| g.clone()).unwrap_or_default()
    }

    /// Clears all captured [`EmailMessage`]s.
    pub fn clear(&self) {
        if let Ok(mut guard) = self.sent.write() {
            guard.clear();
        }
    }

    /// Asserts that no email was sent.
    pub fn assert_nothing_sent(&self) {
        assert!(
            self.sent().is_empty(),
            "expected no emails, got {:?}",
            self.sent()
        );
    }

    /// Asserts that exactly `expected` emails were sent.
    pub fn assert_sent_count(&self, expected: usize) {
        let sent = self.sent();
        assert_eq!(sent.len(), expected, "sent emails: {sent:?}");
    }

    /// Asserts that at least one email was sent to `recipient`, returning matching messages.
    pub fn assert_sent_to(&self, recipient: &str) -> Vec<EmailMessage> {
        let matching: Vec<EmailMessage> = self
            .sent()
            .into_iter()
            .filter(|msg| msg.to.iter().any(|addr| addr == recipient))
            .collect();
        assert!(
            !matching.is_empty(),
            "expected at least one email sent to '{recipient}', but none were recorded"
        );
        matching
    }

    /// Asserts that no email was sent to `recipient`.
    pub fn assert_not_sent_to(&self, recipient: &str) {
        let matching: Vec<EmailMessage> = self
            .sent()
            .into_iter()
            .filter(|msg| msg.to.iter().any(|addr| addr == recipient))
            .collect();
        assert!(
            matching.is_empty(),
            "expected no email sent to '{recipient}', got {matching:?}"
        );
    }

    /// Asserts at least one email matches `predicate`, returning all matches.
    pub fn assert_sent_matching(
        &self,
        predicate: impl Fn(&EmailMessage) -> bool,
    ) -> Vec<EmailMessage> {
        let matching: Vec<EmailMessage> =
            self.sent().into_iter().filter(|m| predicate(m)).collect();
        assert!(
            !matching.is_empty(),
            "expected at least one email to match the predicate, got {:?}",
            self.sent()
        );
        matching
    }
}

impl Mailer for TestMailer {
    fn send<'a>(&'a self, message: EmailMessage) -> BoxFuture<'a, Result<(), MailerError>> {
        Box::pin(async move {
            if let Some(err) = self.fail_next.lock().unwrap().take() {
                return Err(err);
            }
            let mut guard = self
                .sent
                .write()
                .map_err(|e| MailerError::Send(format!("TestMailer lock poisoned: {e}")))?;
            guard.push(message);
            Ok(())
        })
    }

    fn send_template<'a>(
        &'a self,
        from: &'a str,
        to: Vec<String>,
        template_name: &'a str,
        context: serde_json::Value,
    ) -> BoxFuture<'a, Result<(), MailerError>> {
        Box::pin(async move {
            let msg = if let Some(templates) = &self.templates {
                let rendered = templates.render(template_name, &context)?;
                let mut msg = EmailMessage::new(from, to, rendered.subject);
                if let Some(text) = rendered.text_body {
                    msg = msg.with_text_body(text);
                }
                if let Some(html) = rendered.html_body {
                    msg = msg.with_html_body(html);
                }
                msg
            } else {
                EmailMessage::new(from, to, template_name).with_text_body(context.to_string())
            };
            self.send(msg).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rume_messaging::mailer::EmailTemplate;

    #[tokio::test]
    async fn test_mailer_captures_sent_emails() {
        let mailer = TestMailer::new();
        let dyn_mailer: &dyn Mailer = &mailer;

        let msg = EmailMessage::new(
            "noreply@example.test",
            vec!["alice@example.test".to_string()],
            "Reset your password",
        )
        .with_text_body("Click here to reset");

        dyn_mailer.send(msg).await.expect("send");

        let all = mailer.sent();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].subject, "Reset your password");
        assert_eq!(all[0].text_body.as_deref(), Some("Click here to reset"));

        let alice_msgs = mailer.assert_sent_to("alice@example.test");
        assert_eq!(alice_msgs.len(), 1);
        mailer.assert_sent_count(1);
        mailer.assert_sent_matching(|m| m.subject.contains("Reset"));

        mailer.clear();
        mailer.assert_nothing_sent();
        mailer.assert_not_sent_to("alice@example.test");
    }

    #[tokio::test]
    async fn templates_are_rendered_and_failures_surface() {
        let mut templates = TemplateRenderer::new();
        templates
            .register_template(
                "welcome",
                EmailTemplate {
                    subject: "Hi {{ name }}".into(),
                    text_body: Some("Welcome, {{ name }}".into()),
                    html_body: None,
                },
            )
            .expect("register");
        let mailer = TestMailer::new().with_templates(templates);

        mailer
            .send_template(
                "noreply@example.test",
                vec!["bob@example.test".into()],
                "welcome",
                serde_json::json!({ "name": "Bob" }),
            )
            .await
            .expect("send template");

        let sent = mailer.assert_sent_to("bob@example.test");
        assert_eq!(sent[0].subject, "Hi Bob");
        assert_eq!(sent[0].text_body.as_deref(), Some("Welcome, Bob"));

        mailer.fail_next(MailerError::Send("smtp down".into()));
        let err = mailer
            .send(EmailMessage::new(
                "noreply@example.test",
                vec!["bob@example.test".into()],
                "x",
            ))
            .await
            .expect_err("next send fails");
        assert!(matches!(err, MailerError::Send(_)));
    }
}
