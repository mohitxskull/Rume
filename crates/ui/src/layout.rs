//! Layout primitives.

use rume_views::{Html, html};

use crate::IntoContent;

/// A titled content card.
#[derive(Clone, Debug)]
pub struct Card {
    title: Html,
    body: Html,
}

impl Card {
    /// Creates a card with escaped text (or trusted [`Html`]).
    pub fn new(title: impl IntoContent, body: impl IntoContent) -> Self {
        Self {
            title: title.into_content(),
            body: body.into_content(),
        }
    }

    /// Renders the card.
    pub fn render(&self) -> Html {
        html! {
            crate = rume_views;
            <section class="card">
                <h2 class="card-title">{ &self.title }</h2>
                <div class="card-body">{ &self.body }</div>
            </section>
        }
    }
}

#[cfg(test)]
mod tests {
    use rume_views::Html;

    use super::Card;

    #[test]
    fn card_escapes_text_and_trusts_html() {
        let card = Card::new("<Title>", Html::raw("<p>Body</p>")).render();
        assert_eq!(
            card.as_str(),
            "<section class=\"card\"><h2 class=\"card-title\">&lt;Title&gt;</h2><div class=\"card-body\"><p>Body</p></div></section>"
        );
    }
}
