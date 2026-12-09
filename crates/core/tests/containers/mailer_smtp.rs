//! Live SMTP mailer conformance against Mailpit.

#![cfg(feature = "mailer")]

use std::time::Duration;

use rume::mailer::{EmailMessage, Mailer, SmtpConfig, SmtpMailer};
use secrecy::SecretString;
use serde_json::Value;

use crate::common::containers;

fn mailer(starttls: bool, credentials: Option<(&str, &str)>) -> SmtpMailer {
    let (host, port) = containers::smtp_addr();
    let mut config = SmtpConfig::new(host, port)
        .with_starttls(starttls)
        .with_timeout(Duration::from_secs(10));
    if let Some((username, password)) = credentials {
        config = config.with_credentials(username, SecretString::from(password));
    }
    SmtpMailer::new(config).expect("create SMTP mailer")
}

fn mailpit_get(path: &str) -> Value {
    let url = format!("{}{path}", containers::mailpit_api_url());
    let mut response = ureq::get(&url)
        .call()
        .unwrap_or_else(|err| panic!("Mailpit GET {path} failed: {err}"));
    let body = response.body_mut().read_to_string().expect("Mailpit body");
    serde_json::from_str(&body).expect("Mailpit returns JSON")
}

async fn purge_mailpit() {
    let info_url = format!("{}/api/v1/info", containers::mailpit_api_url());
    let ready = containers::wait_until(Duration::from_secs(30), move || {
        let info_url = info_url.clone();
        async move { ureq::get(&info_url).call().is_ok() }
    })
    .await;
    assert!(ready, "Mailpit API never became ready");
    // Why discard the body: Mailpit answers DELETE with `text/plain` "OK".
    ureq::delete(&format!(
        "{}/api/v1/messages",
        containers::mailpit_api_url()
    ))
    .call()
    .expect("purge Mailpit");
}

async fn wait_for_message(subject: &str) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let listing = mailpit_get("/api/v1/messages");
        if let Some(message) = listing["messages"]
            .as_array()
            .and_then(|messages| messages.iter().find(|m| m["Subject"] == subject))
        {
            let id = message["ID"].as_str().expect("message ID");
            return mailpit_get(&format!("/api/v1/message/{id}"));
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "Mailpit never received a message with subject '{subject}'"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn smtp_mailer_delivers_text_and_html_bodies_to_mailpit() {
    purge_mailpit().await;
    let subject = format!("rume-smtp-{}", uuid::Uuid::new_v4().simple());
    let message = EmailMessage::new(
        "sender@rume.test",
        vec!["recipient@rume.test".to_string()],
        subject.clone(),
    )
    .with_text_body("plain body")
    .with_html_body("<p>html body</p>");

    mailer(false, None).send(message).await.expect("send");

    let received = wait_for_message(&subject).await;
    assert_eq!(received["Subject"], subject);
    assert!(
        received["To"].as_array().is_some_and(|to| to
            .iter()
            .any(|addr| addr["Address"] == "recipient@rume.test")),
        "recipient missing from delivered message: {received:?}"
    );
    assert_eq!(received["From"]["Address"], "sender@rume.test");
    assert_eq!(
        received["Text"].as_str().unwrap_or_default().trim(),
        "plain body"
    );
    assert!(
        received["HTML"]
            .as_str()
            .unwrap_or_default()
            .contains("html body"),
        "HTML body missing: {received:?}"
    );
}

#[tokio::test]
async fn smtp_mailer_authenticates_with_mailpit() {
    purge_mailpit().await;
    let subject = format!("rume-smtp-auth-{}", uuid::Uuid::new_v4().simple());
    let message = EmailMessage::new(
        "auth@rume.test",
        vec!["to@rume.test".into()],
        subject.clone(),
    )
    .with_text_body("authenticated body");

    mailer(false, Some(("user", "password")))
        .send(message)
        .await
        .expect("authenticated send");

    let received = wait_for_message(&subject).await;
    assert_eq!(
        received["Text"].as_str().unwrap_or_default().trim(),
        "authenticated body"
    );
}

#[tokio::test]
async fn smtp_mailer_required_starttls_fails_closed_without_tls() {
    // Why: Mailpit speaks plaintext here. `starttls_relay` is `Tls::Required`,
    // so the send must fail instead of silently downgrading to plaintext.
    let message = EmailMessage::new("tls@rume.test", vec!["to@rume.test".into()], "tls probe")
        .with_text_body("must not be sent in the clear");

    let result = mailer(true, None).send(message).await;
    assert!(
        result.is_err(),
        "required STARTTLS must not fall back to plaintext, got {result:?}"
    );
}
