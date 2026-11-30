cmake_minimum_required(VERSION 3.22)
get_filename_component(manifest "${CMAKE_CURRENT_LIST_FILE}" REALPATH)
get_filename_component(suite "${manifest}" DIRECTORY)
get_filename_component(workspace "${suite}" DIRECTORY)
if(al1s_smoke_only)
    set(ctest_temp "${workspace}/Testing/Temporary")
else()
    set(ctest_temp "${suite}/Testing/Temporary")
endif()

function(workspace_test name category directory)
    add_test("${name}" ${ARGN})
    set_tests_properties("${name}" PROPERTIES
        WORKING_DIRECTORY "${workspace}/${directory}"
        LABELS "${category}")
    if("$ENV{PYTEST_DEBUG_TEMPROOT}" STREQUAL "" AND
       (ARGV3 STREQUAL backend_python OR ARGV3 STREQUAL linux_python))
        set_tests_properties("${name}" PROPERTIES
            ENVIRONMENT_MODIFICATION "PYTEST_DEBUG_TEMPROOT=set:${ctest_temp}")
    endif()
    if(category MATCHES "^(performance|deployment|integration)$")
        set_tests_properties("${name}" PROPERTIES ENVIRONMENT "NO_COLOR=1;FORCE_COLOR=0")
        # Nextest counts filter exclusions as skipped and uses --no-tests fail for an empty selection.
        if(NOT ARGV3 STREQUAL cargo_nextest)
            set_tests_properties("${name}" PROPERTIES FAIL_REGULAR_EXPRESSION "[1-9][0-9]* skipped;SKIPPED ")
        endif()
    endif()
endfunction()

if(CMAKE_HOST_WIN32)
    set(venv_bin Scripts)
    set(npm_command npm.cmd)
    set(gradle_command gradle.bat)
else()
    set(venv_bin bin)
    set(npm_command npm)
    set(gradle_command gradle)
endif()

set(backend backend/al1s-backend)
set(linux_terminal terminals/al1s-terminal-linux)
set(android terminals/al1s-terminal-android)
find_program(npm NAMES "${npm_command}" NO_CACHE)
find_program(gradle NAMES "${gradle_command}" HINTS "${workspace}/.tool-cache/gradle-8.13/bin" NO_CACHE)
find_program(backend_python NAMES python3.12 python python3 NAMES_PER_DIR HINTS "${workspace}/${backend}/.venv/${venv_bin}" NO_CACHE)
find_program(linux_python NAMES python3.12 python python3 NAMES_PER_DIR HINTS "${workspace}/${linux_terminal}/.venv/${venv_bin}" NO_CACHE)

workspace_test(frontend smoke al1s-frontend "${npm}" test)
workspace_test(backend smoke "${backend}" "${backend_python}" -m pytest -ra)
workspace_test(discord smoke backend/al1s-bot "${npm}" test)
workspace_test(linux-terminal smoke "${linux_terminal}" "${linux_python}" -m pytest -ra)
workspace_test(android-unit smoke "${android}" "${gradle}" --no-daemon :app:testDebugUnitTest)
if(al1s_smoke_only)
    return()
endif()

find_program(cargo_nextest NAMES cargo-nextest HINTS "$ENV{USERPROFILE}/.cargo/bin" "$ENV{HOME}/.cargo/bin" NO_CACHE)
workspace_test(rust-retained-logs regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored all
    -E "test(retained_logs_tests::)")
set_tests_properties(rust-retained-logs PROPERTIES
    ENVIRONMENT "AL1S_REFERENCE_PYTHON=${backend_python}"
    FAIL_REGULAR_EXPRESSION "0 tests run")
workspace_test(rust-version-probe regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored all
    -E "test(version_probe_tests::)")
workspace_test(rust-maa-parity regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored all
    -E "package(al1s-maa) | test(task_package_tests::)")
workspace_test(rust-component-inventory regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored all
    -E "test(component_inventory_tests::)")
set_tests_properties(rust-maa-parity rust-component-inventory PROPERTIES
    ENVIRONMENT "AL1S_REFERENCE_PYTHON=${backend_python}"
    FAIL_REGULAR_EXPRESSION "0 tests run")
workspace_test(rust-platform-runtime regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored all
    -E "test(platform_runtime_tests::)")
workspace_test(integration-rust-key-rotation integration "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored only
    -E "test(key_rotation::tests::)")
workspace_test(rust-media-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(media_tests::)")
set_tests_properties(rust-media-contract PROPERTIES
    ENVIRONMENT "AL1S_REFERENCE_PYTHON=${backend_python}")
workspace_test(rust-task-media-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(media::task::tests::) | test(media::task::diagnostics::tests::) | test(media::task::review::tests::) | test(http::task_media::tests::)")
set_tests_properties(rust-task-media-contract PROPERTIES ENVIRONMENT "AL1S_REFERENCE_PYTHON=${backend_python}")
workspace_test(integration-rust-task-media-postgres integration "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored only
    -E "test(media::task::postgres_tests::)")
workspace_test(rust-maa-quick-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(quick_tests::tests::) | test(quick_tests::events::tests::) | test(quick_tests::static_check::tests::) | test(http::quick_tests::tests::)")
set_tests_properties(rust-maa-quick-contract PROPERTIES ENVIRONMENT "AL1S_REFERENCE_PYTHON=${backend_python}")
workspace_test(rust-maa-catalog-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(maa_catalog::mutations::tests::) | test(maa_catalog::application_icon::tests::) | test(maa_catalog::editor_creation::tests::) | test(maa_catalog::strategies::mutations::tests::) | test(http::maa_catalog::tests::)")
set_tests_properties(rust-maa-catalog-contract PROPERTIES ENVIRONMENT "AL1S_REFERENCE_PYTHON=${backend_python}")
workspace_test(rust-maa-archive-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(maa_archive::wire::tests::) | test(maa_archive::reader::tests::) | test(maa_archive::prepare::tests::) | test(http::maa_archive::tests::) | test(http::maa_images::tests::)")
set_tests_properties(rust-maa-archive-contract PROPERTIES ENVIRONMENT "AL1S_REFERENCE_PYTHON=${backend_python}")
workspace_test(integration-rust-maa-catalog-postgres integration "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored only
    -E "test(maa_catalog::postgres_tests::) | test(maa_archive::admission::tests::) | test(http::maa_archive::execution_tests::) | test(http::maa_images::tests::image_roundtrip)")
workspace_test(integration-rust-maa-quick-postgres integration "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored only
    -E "test(quick_tests::tests::candidate_gate_claim_stop_and_result_are_bound_to_one_session)")
workspace_test(rust-lineup-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(http::lineup::tests::) | test(lineup::uploads::tests::) | test(lineup::results::tests::)")
workspace_test(rust-appearance-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(http::appearance::tests::)")
set_tests_properties(rust-lineup-contract PROPERTIES ENVIRONMENT "AL1S_REFERENCE_PYTHON=${backend_python}")
workspace_test(integration-rust-lineup-postgres integration "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored only
    -E "test(http::lineup::tests::) | test(delivery::lineup_tests::)")
workspace_test(rust-artifact-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(artifact_tests::)")
workspace_test(rust-delivery-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(delivery_tests::)")
set_tests_properties(rust-delivery-contract PROPERTIES
    ENVIRONMENT "AL1S_REFERENCE_PYTHON=${backend_python}")
workspace_test(rust-materialization-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(scheduler_selection::) | test(maa_materialization::)")
workspace_test(rust-mqtt-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(mqtt_contract::) | test(mqtt_session_contract::) | test(outbox_notification_contract::)")
set_tests_properties(rust-mqtt-contract PROPERTIES
    ENVIRONMENT "AL1S_REFERENCE_PYTHON=${backend_python}")
workspace_test(rust-notification-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(transport::notification_contract::) | test(review_lexicon_contract::) | test(http::notifications::tests::)")
workspace_test(rust-bot-control-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(http::bot_control::tests::)")
workspace_test(rust-bot-service-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(http::bot_services::tests::) | test(bot_services::runtime::tests::)")
workspace_test(integration-rust-bot-service-postgres integration "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored only
    -E "test(http::bot_services::tests::) | test(bot_services::runtime::tests::)")
workspace_test(integration-rust-notification-postgres integration "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored only
    -E "test(http::notifications::tests::)")
workspace_test(integration-rust-lexicon-postgres integration "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored only
    -E "test(review_lexicon_contract::)")
set_tests_properties(integration-rust-lexicon-postgres PROPERTIES
    ENVIRONMENT_MODIFICATION "AL1S_REFERENCE_PYTHON=set:${backend_python}")
set_tests_properties(rust-notification-contract PROPERTIES
    ENVIRONMENT "AL1S_REFERENCE_PYTHON=${backend_python}")
workspace_test(rust-editor-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(editor_tests::) | test(editor_hub_tests::) | test(editor_store_tests::)")
workspace_test(integration-rust-editor-postgres integration "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored only
    -E "test(editor_store_tests::editor_reads_and_idempotent_reports_do_not_wait_for_the_active_row_lock)")
workspace_test(rust-terminal-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(terminal_capability_tests::) | test(terminal_http_tests::) | test(terminal_lifecycle_tests::) | test(setup_check_tests::)")
set_tests_properties(rust-terminal-contract PROPERTIES ENVIRONMENT "AL1S_REFERENCE_PYTHON=${backend_python}")
workspace_test(rust-component-release-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(component_releases::verification::tests::)")
workspace_test(integration-rust-component-release integration "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored only
    -E "test(component_releases::verification::tests::)")
workspace_test(rust-component-operation-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(component_operations::tests::)")
workspace_test(integration-rust-component-operation integration "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored only
    -E "test(component_operations::tests::)")
workspace_test(rust-linux-maintenance-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(component_operations::linux_tests::)")
workspace_test(integration-rust-linux-maintenance integration "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored only
    -E "test(component_operations::linux_tests::)")
workspace_test(rust-linux-release-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(linux_releases::tests::)")
workspace_test(integration-rust-linux-release integration "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored only
    -E "test(linux_releases::tests::)")
workspace_test(rust-bot-update-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(bot_updates::tests::)")
workspace_test(integration-rust-bot-updates integration "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored only
    -E "test(bot_updates::tests::)")
workspace_test(rust-bot-proxy-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(http::bot_proxy::tests::)")
workspace_test(integration-rust-bot-proxy integration "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored only
    -E "test(http::bot_proxy::tests::)")
workspace_test(rust-device-path-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(device_path_tests::) | test(target_device_tests::)")
workspace_test(integration-rust-device-path-postgres integration "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored only
    -E "test(device_path_tests::postgres_transfer_commits_device_and_authority_only_after_matching_release)")
workspace_test(rust-scheduling-control-contract regression "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail
    -E "test(scheduler::control::creation::tests::) | test(scheduler::control::queries::tests::) | test(scheduler::control::schedules::tests::) | test(http::work::tests::)")
set_tests_properties(rust-scheduling-control-contract PROPERTIES ENVIRONMENT "AL1S_REFERENCE_PYTHON=${backend_python}")
workspace_test(integration-rust-scheduling-postgres integration "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored only
    -E "test(scheduler::control::postgres_tests::)")
workspace_test(integration-rust-terminal-postgres integration "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored only
    -E "test(terminal_lifecycle_tests::registry_consumes_grants_once_and_preserves_terminal_lifecycle_events)")
workspace_test(integration-rust-media-postgres integration "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored only
    -E "test(media_tests::media_worker_preserves_references_and_retries)")

set(vitest "${suite}/vitest.config.mjs")
workspace_test(frontend-regression regression al1s-frontend "${npm}" test -- --config "${vitest}" --dir "${suite}/frontend/regression")
workspace_test(discord-regression regression backend/al1s-bot "${npm}" test -- --config "${vitest}" --dir "${suite}/discord")
workspace_test(linux-regression regression "${linux_terminal}" "${linux_python}" -m pytest -c pyproject.toml -o pythonpath=../../automation-tests/linux -ra "${suite}/linux/tests")
workspace_test(android-regression regression "${android}" "${gradle}" --no-daemon --init-script "${suite}/android-tests.gradle" :app:testDebugUnitTest)
workspace_test(deployment-logging regression al1s-deployment/logging "${backend_python}" -m pytest -ra "${suite}/logging")
workspace_test(qq-image-search regression al1s-deployment node --test "${suite}/deployment/check_qq_image_search_engines.mjs")

set(backend_tests "${suite}/backend/tests")
set(backend_pytest "${backend_python}" -m pytest -c pyproject.toml -o pythonpath=../../automation-tests/backend -ra)
workspace_test(integration-platform-key-rotation integration "${backend}" ${backend_pytest}
    "${backend_tests}/test_platform_key_rotation_postgres.py")
set(batch_case test_inventory_is_batched_and_distinguishes_maa_agent_and_offline_observation)
set(query_case test_large_terminal_inventory_uses_one_query_per_page)
workspace_test(backend-regression regression "${backend}" ${backend_pytest} "${backend_tests}"
    "--ignore=${backend_tests}/test_terminal_health_postgres.py"
    "--ignore=${backend_tests}/test_setup_check_database.py"
    "--ignore=${backend_tests}/test_device_path_database.py" -m "not integration and not contract"
    -k "not ${batch_case} and not ${query_case}")
workspace_test(performance-batching performance "${backend}" ${backend_pytest} "${backend_tests}/test_component_inventory.py::${batch_case}")
workspace_test(performance-postgres performance "${backend}" ${backend_pytest} "${backend_tests}/test_component_postgres.py::${query_case}")
workspace_test(performance-rust-postgres performance "${backend}"
    "${cargo_nextest}" nextest run --workspace --locked --no-tests fail --run-ignored only
    -E "test(postgres_inventory_tests::)")
workspace_test(lineup-migration deployment "${backend}" ${backend_pytest} "${backend_tests}/integration/test_lineup_workspace.py")
workspace_test(integration-scheduling-python-postgres integration "${backend}"
    ${backend_pytest} "${backend_tests}/integration/test_execution_scheduling.py")
workspace_test(integration-review-python-postgres integration "${backend}"
    ${backend_pytest} "${backend_tests}/integration/test_failure_review.py")
set_tests_properties(lineup-migration integration-scheduling-python-postgres integration-review-python-postgres
    PROPERTIES RESOURCE_LOCK lineup_test)
workspace_test(maa-migration deployment "${backend}" ${backend_pytest} "${backend_tests}/integration/test_maa_script_deletion.py")
workspace_test(integration-maa-quick-python-postgres integration "${backend}"
    ${backend_pytest} "${backend_tests}/integration/test_quick_test_control.py")
workspace_test(integration-maa-catalog-python-postgres integration "${backend}"
    ${backend_pytest} "${backend_tests}/integration/test_maa_direct_save.py"
    "${backend_tests}/integration/test_maa_editor_applicability.py"
    "${backend_tests}/integration/test_maa_application_deletion.py"
    "${backend_tests}/integration/test_maa_application_icons.py")
workspace_test(s3-contract integration "${backend}" ${backend_pytest} "${backend_tests}/contract/test_s3_contract.py")
workspace_test(mqtt-contract integration "${backend}" ${backend_pytest} "${backend_tests}/contract/test_mqtt_contract.py")
workspace_test(integration-editor-python-postgres integration "${backend}"
    ${backend_pytest} "${backend_tests}/integration/test_editor_sessions.py")
workspace_test(integration-terminal-python-postgres integration "${backend}"
    ${backend_pytest} "${backend_tests}/integration/test_execution_resources.py"
    "${backend_tests}/test_terminal_health_postgres.py")
set_tests_properties(integration-rust-terminal-postgres integration-rust-device-path-postgres
    integration-rust-scheduling-postgres integration-rust-task-media-postgres integration-rust-maa-quick-postgres
    integration-terminal-python-postgres integration-maa-quick-python-postgres maa-migration
    integration-rust-maa-catalog-postgres integration-maa-catalog-python-postgres integration-rust-lineup-postgres
    integration-rust-notification-postgres integration-rust-lexicon-postgres integration-rust-bot-service-postgres
    integration-rust-component-release integration-rust-component-operation integration-rust-linux-maintenance
    integration-rust-linux-release integration-rust-bot-updates integration-rust-bot-proxy
    integration-rust-key-rotation integration-platform-key-rotation
    PROPERTIES RESOURCE_LOCK al1s_execution_test)
workspace_test(integration-android-terminal-python-postgres integration "${backend}"
    ${backend_pytest} "${backend_tests}/test_setup_check_database.py"
    "${backend_tests}/test_device_path_database.py")
set(deploy_checks "${suite}/deployment")
set(image_db "${deploy_checks}/test_image_search_commands_postgres.py")
set(p0_runtime "${deploy_checks}/test_p0_runtime_integration.py")
set(p0_rollback "${deploy_checks}/test_p0_first_cut_rollback.py")
set(p0_syslog "${deploy_checks}/test_p0_syslog_routes.py")
set(p0_terminal "${deploy_checks}/test_p0_terminal_roundtrip.py")
set(p0_notification "${deploy_checks}/test_p0_notification_provider.py")
set(p0_discord "${deploy_checks}/test_p0_discord_worker.py")
set(p0_qq "${deploy_checks}/test_p0_qq_runtime.py")
set(p0_ops "${deploy_checks}/test_p0_ops_upgrade.py")
set(retired_platform "${deploy_checks}/test_unified_platform.py")
set(proxy_case test_nginx_forwards_all_eight_slow_tests_and_keeps_generic_timeout)
workspace_test(deployment-contracts deployment al1s-deployment "${backend_python}" -m pytest -ra "${deploy_checks}" "--ignore=${image_db}" "--ignore=${p0_runtime}" "--ignore=${p0_rollback}" "--ignore=${p0_syslog}" "--ignore=${p0_terminal}" "--ignore=${p0_notification}" "--ignore=${p0_discord}" "--ignore=${p0_qq}" "--ignore=${p0_ops}" "--ignore=${retired_platform}" -k "not ${proxy_case}")
workspace_test(p0-runtime-compose deployment al1s-deployment "${backend_python}" -m pytest -ra "${p0_runtime}")
workspace_test(p0-first-cut-rollback deployment al1s-deployment "${backend_python}" -m pytest -ra "${p0_rollback}")
workspace_test(p0-syslog-routes deployment al1s-deployment "${backend_python}" -m pytest -ra -s "${p0_syslog}")
workspace_test(p0-terminal-roundtrip deployment al1s-deployment "${backend_python}" -m pytest -ra "${p0_terminal}")
workspace_test(p0-notification-provider deployment al1s-deployment "${backend_python}" -m pytest -ra "${p0_notification}")
workspace_test(p0-discord-worker deployment al1s-deployment "${backend_python}" -m pytest -ra "${p0_discord}")
workspace_test(p0-qq-runtime deployment al1s-deployment "${backend_python}" -m pytest -ra "${p0_qq}")
workspace_test(p0-ops-upgrade deployment al1s-deployment "${backend_python}" -m pytest -ra "${p0_ops}")
workspace_test(image-search-postgres deployment al1s-deployment "${backend_python}" -m pytest -ra "${image_db}")
workspace_test(gateway-runtime deployment al1s-deployment "${backend_python}" -m pytest -ra "${deploy_checks}/test_image_search_gateway.py::${proxy_case}")

set(frontend_gates "${suite}/frontend/deployment")
file(GLOB candidates RELATIVE "${frontend_gates}" "${frontend_gates}/*.test.ts")
foreach(candidate IN LISTS candidates)
    string(REGEX REPLACE "[.]test[.]ts$" "" name "${candidate}")
    workspace_test("frontend-${name}" deployment al1s-frontend "${npm}" test -- --config "${vitest}" --dir "${frontend_gates}" "${candidate}")
endforeach()
