//! A billing fixture for tests whose subject is not billing.
//!
//! Admission refuses a billable request when no price is in force, and answers `402` to a tenant with no balance
//! (`platform/docs/billing.md`). A test about requests, datasets, or projects still files billable requests. This
//! fixture loads a test price catalog and gives every tenant created afterwards a prepaid balance, so such a test
//! runs its own subject. A test about billing never uses it: it loads its own prices and pays for what it files.

use melt_pg::Connection;

/// The prepaid balance, in USD minor units, each tenant gets.
pub const FUNDS_MINOR: u64 = 1_000_000;

/// Load price version 1 (test prices, one per service kind) and prepay [`FUNDS_MINOR`] for every tenant created
/// from now on. Run it on a seeded database before any tenant is claimed.
pub fn price_and_fund_every_tenant(db: &mut Connection) {
    db.batch_execute(&format!(
        "insert into price_versions (version, currency) values (1, 'USD');
         insert into prices (price_version, service, unit, unit_price_minor) values
             (1, 'audit', 'run', 5), (1, 'ci', 'run', 10), (1, 'task', 'run', 15),
             (1, 'deployment', 'deploy', 20), (1, 'dave', 'reply', 100);
         create or replace function test_fund_every_tenant() returns trigger language plpgsql as $$
         declare
             payment uuid := gen_random_uuid();
         begin
             insert into payments (payment_id, tenant_id, currency, owed_minor, prepaid_minor, amount_minor,
                 provider, provider_session)
             values (payment, new.tenant_id::text, 'USD', 0, {FUNDS_MINOR}, {FUNDS_MINOR}, 'mock',
                 gen_random_uuid()::text);
             insert into balance_credits (tenant_id, currency, amount_minor, source, payment_id, settlement_key)
             values (new.tenant_id::text, 'USD', {FUNDS_MINOR}, 'payment', payment, gen_random_uuid()::text);
             return new;
         end $$;
         create trigger test_fund_every_tenant after insert on tenants
             for each row execute function test_fund_every_tenant();"
    ))
    .unwrap();
}
