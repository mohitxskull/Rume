use rume_macros::Model;

#[derive(Model)]
#[model(table = "posts", crate = "rume_data::model")]
struct Post {
    #[key]
    id: i64,
    title: String,
    views: i64,
}

fn main() {
    // `title` is `Column<String>`; comparing it to an integer must not compile.
    let _ = Post::title.gt(5_i64);
    let _ = Post::views.eq("not a number");
}
