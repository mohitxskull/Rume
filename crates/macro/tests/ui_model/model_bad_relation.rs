use rume_macros::Model;

#[derive(Model)]
#[model(table = "posts", crate = "rume_data::model")]
struct Post {
    #[key]
    id: i64,
    // A relationship field must be `BelongsTo<T>`, not a raw foreign key.
    #[belongs_to]
    user: i64,
}

fn main() {}
