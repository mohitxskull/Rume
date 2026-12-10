use rume_macros::Model;

#[derive(Model)]
#[model(table = "posts", crate = "rume_data::model")]
struct Post {
    #[key]
    id: i64,
    #[tenant]
    tenant_id: i64,
}

fn main() {}
