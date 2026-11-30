mod artifacts;
mod bot_control;
mod bot_proxy;
mod bot_rules;
mod bot_services;
mod bot_updates;
mod component_operations;
mod component_releases;
mod credentials;
mod delivery;
mod device_paths;
mod editor;
pub mod http;
pub mod inventory;
mod json_wire;
mod lineup;
mod linux_releases;
mod maa_archive;
mod maa_catalog;
mod maa_images;
mod maintenance;
mod media;
mod mqtt;
mod notification;
mod outbox;
pub mod package;
mod page_cursor;
mod quick_tests;
pub mod retained_logs;
pub mod runtime;
mod scheduler;
mod secret_cipher;
pub mod storage;
mod target_devices;
mod terminal_blobs;
mod terminal_maintenance;
mod terminals;
mod unicode;

#[cfg(test)]
#[path = "../../../../../automation-tests/rust/retained_logs.rs"]
mod retained_logs_tests;

#[cfg(test)]
#[path = "../../../../../automation-tests/rust/component_inventory.rs"]
mod component_inventory_tests;

#[cfg(test)]
#[path = "../../../../../automation-tests/rust/task_package.rs"]
mod task_package_tests;

#[cfg(test)]
#[path = "../../../../../automation-tests/rust/component_postgres.rs"]
mod postgres_inventory_tests;
