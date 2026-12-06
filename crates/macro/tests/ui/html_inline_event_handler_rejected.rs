use rume_macros::html;

fn main() {
    let handler = "alert(1)";
    let _ = html! { <button onclick=(handler)>"click"</button> };
}
