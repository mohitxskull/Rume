use rume_macros::Model;

#[derive(Model)]
#[model(tabel = "posts", crate = "rume_data::model")]
struct Post {
    #[key]
    id: i64,
    title: String,
}

fn main() {}
