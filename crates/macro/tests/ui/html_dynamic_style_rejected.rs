use rume_macros::html;

fn main() {
    let css = "body { color: red }";
    let _ = html! { <style>{ css }</style> };
}
