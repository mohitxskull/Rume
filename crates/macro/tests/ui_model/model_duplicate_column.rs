use rume_macros::Model;

#[derive(Model)]
#[model(table = "posts", crate = "rume_data::model")]
struct Post {
    #[key]
    id: i64,
    #[column("title")]
    title: String,
    #[column("title")]
    subtitle: String,
}

fn main() {}
