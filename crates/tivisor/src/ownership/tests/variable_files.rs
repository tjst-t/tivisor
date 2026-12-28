//! The record together with a model of the store of the UEFI variables. The crate `tivisor-variables` runs
//! the same steps with the real store.

use super::files::TestDirectory;
use crate::ownership;
use crate::saved::SavedId;

#[path = "../../../tests/common/variable_world.rs"]
pub(super) mod variable_world;

fn saved_id(byte: u8) -> SavedId {
    SavedId([byte; 16])
}

#[test]
fn there_is_always_a_way_to_go_on_with_the_right_variables() {
    let directory = TestDirectory::new();
    let check = variable_world::there_is_always_a_way_to_go_on_with_the_right_variables::<
        variable_world::Model,
    >;
    assert!(check(4, &directory.0) > 10_000);
}
