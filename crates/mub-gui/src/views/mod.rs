// The big tabs are packages of their own, so a change in one does not rebuild the others.
pub use mub_ui_archive as archive;
pub use mub_ui_discover as discover;
pub use mub_ui_instance as instance_detail;
pub use mub_ui_replays as replays;
pub use mub_ui_servers as servers;
pub use mub_ui_wall as wall;

pub mod accounts;
pub mod collections;
pub mod config;
pub mod instances;
pub mod manhattan;

mod appearance;
