//! Tenant, registration, import, quota and deployment-setting tests.
//!
//! Each module was its own test program until 2026-12-04 (owner ruling:
//! group the small ones). A test is named `<module>::<test>`.

mod access_profiles;
mod attached_tenant;
mod deployment_quotas;
mod deployment_security;
mod deployment_settings;
mod exit_ops_versions;
mod import_blobs;
mod import_op;
mod key_release_metered;
mod member_release;
mod orphans;
mod people_reads;
mod quotas;
mod registrations;
mod release_check;
mod tenant_builds;
mod tenant_identities;
mod tenant_touches;
