//! Integration tests.

#[allow(
    dead_code,
    reason = "fixture helpers are consumed test-by-test; not every test uses every helper"
)]
mod fixtures;
#[allow(
    dead_code,
    reason = "Ironwood note fixture helpers are consumed test-by-test; not every test uses every helper"
)]
mod ironwood_note_fixtures;
#[allow(
    dead_code,
    reason = "reorg fixture helpers are consumed test-by-test; not every test uses every helper"
)]
mod reorg_fixtures;

mod anchored_scan_reads_both_boundaries_together;
mod beta1_wallet_upgrade;
mod capabilities_reports;
mod circuit_breaker_opens_after_threshold;
mod create_refuses_storage_with_an_account;
mod create_then_create_returns_already_exists;
mod create_then_open_round_trip;
mod create_then_open_round_trip_in_memory;
mod derive_address_populates_transparent;
mod export_payment_disclosure_requires_retained_pczt;
mod export_viewing_keys_round_trip;
mod extracted_pczt_inputs_survive_a_rebuild;
mod get_account_balance_round_trip;
mod incoming_memo_is_retrieved_on_request;
mod list_exposed_addresses_round_trip;
mod list_unspent_shielded_notes_round_trip;
mod metrics_snapshot_round_trip;
mod network_mismatch_fails_closed;
mod observe_emits_scan_progress;
mod observe_pending_receives;
mod open_or_create_account_round_trip;
mod open_without_seal_returns_no_sealed_seed;
mod pczt_signed_before_a_rebuild_submits_after_it;
mod pczt_signer_export_round_trip;
mod pczt_signer_keeps_signed_and_foreign_orchard_actions;
mod pczt_signer_keeps_signed_and_foreign_sapling_spends;
mod pczt_signer_keeps_signed_transparent_inputs;
mod pending_broadcast_across_an_upgrade_is_released;
mod pending_transparent_inputs_round_trip;
mod propose_previews_the_send;
mod propose_rejects_memo_on_transparent;
mod propose_rejects_network_mismatch;
mod prove_pczt_unseals_only_for_sapling_spends;
mod reserve_hold_round_trip;
mod reserve_rechecks_spendable_notes;
mod send_binds_its_key_before_submitting;
mod send_confirms_a_queued_broadcast;
mod send_outcome_reports_the_paid_fee;
mod send_payment_rejects_stale_target_expiry;
mod send_payment_request_pays_in_one_transaction;
mod send_payment_short_circuits_on_known_idempotency_key;
mod send_shielded_sweep_pays_the_approved_quote;
mod shield_judges_maturity_at_the_source_tip;
mod shielded_receives_name_the_paid_address;
mod sync_catches_up_to_tip;
mod sync_drains_bulk_ranges;
mod sync_driver_checks_source_reorg_window;
mod sync_driver_follows_chain;
mod sync_driver_halts_on_stalled_source;
mod sync_driver_keeps_publishing;
mod sync_driver_keeps_the_ledger;
mod sync_driver_resumes_chain_events;
mod sync_driver_rewinds_to_fork_point;
mod sync_driver_self_heals;
mod sync_driver_slow_progress;
mod sync_keeps_the_balance_while_it_scans;
mod sync_network_mismatch;
mod sync_observes_committed_progress;
mod sync_retries_retryable_chain_failures;
mod sync_skips_tree_root_check_for_empty_pools;
mod sync_survives_epoch_rotation;
mod tex_payment_mined_after_a_rebuild;
mod to_uri_round_trips_through_propose;
mod transaction_history_pages_mined_activity;
mod transparent_recovery_crosses_spent_windows;
mod transparent_utxo_below_the_birthday_is_rescanned;
mod transparent_utxo_refresh_decoupled_from_sync;
mod transparent_utxo_refresh_resumes_after_retries;
mod transparent_utxo_refresh_retires_unreported_outputs;
mod ufvk_prove_pczt_holds_or_releases_sapling_inputs;
mod ufvk_wallet_tracks_without_seed;
#[cfg(feature = "unsafe_plaintext_seed")]
mod unsafe_plaintext_seed_warns;
mod upgrade_pczt_round_trip;
