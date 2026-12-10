use rume::prelude::*;
use rume::Model;

/// A typed model over the `{{table}}` table.
#[derive(Debug, Clone, Serialize, Deserialize, Model)]
#[model(table = "{{table}}")]
pub struct {{Name}} {
    #[key]
    pub id: i64,
}
