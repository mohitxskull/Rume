use rume_macros::html;

fn main() {
    let data = "alert(1)";
    let _ = html! { <script>{ data }</script> };
}
