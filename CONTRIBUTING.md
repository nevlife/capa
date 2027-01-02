# capa 기여 안내

capa 코드를 고치는 사람이 알아야 할 검사와 계약표다. 사용법은 [README.md](README.md)와 `docs/`에 있다.

## 검사

검사는 `pre-commit install`로 활성화한다.

| 언어 | 포맷 | 린트 |
| --- | --- | --- |
| C++ | clang-format | clang-tidy |
| Rust(`capa_core`, `capa_daemon`) | rustfmt | clippy `pedantic`, `-D warnings` |
| Python | ruff-format | flake8(결함 부류), mypy |
| Markdown | markdownlint `--fix` | markdownlint |
| Shell | | shellcheck |
| YAML | | yamllint |

- clang-tidy는 결함 부류, C++ Core Guidelines, CERT 검사를 활성화하고, `.clang-tidy`에 이유를 적은 검사만 비활성화한다. 빌드가 생성한 `compile_commands.json`이 필요하다.
- `unsafe` 블록에는 연산 하나만 넣고 `SAFETY:` 주석을 단다. 이런 블록은 Rust core의 시스템 호출(`capa_core/core/src/sys.rs`, `rt.rs`, `bind.rs`), C ABI(`capa_core/ffi`), capad의 시그널 마스크(`signals.rs`), 커널 프로세스 이벤트 소켓(`procevents.rs`), 기록 이벤트(`records.rs`), 테스트(`tests/reconcile.rs`)에만 있다.
- C 헤더 `capa_core/ffi/include/capa_ffi.h`는 손으로 쓴다. `capa_core/ffi/tests/header.rs`가 헤더의 함수 목록을 crate가 내보내는 함수와 비교하고, 구조체 배치와 상수를 C 컴파일러로 확인하고, 32비트보다 좁은 값 인자를 거절한다. aarch64에서 GCC는 `bool` 인자의 레지스터 상위 비트를 채우지 않고 Rust는 그것을 읽으므로, 플래그는 `int32_t`로 넘긴다.
- `capa_core/Cargo.lock`이나 `capa_daemon/Cargo.lock`이 바뀌면 cargo audit가 RustSec advisory DB와 대조한다. `cargo install cargo-audit`와 네트워크가 필요하다.
- mypy는 추적하는 stub `capa_py/capa/_capa.pyi`로 `capa` 전체를 검사한다.

트리 전체에 걸친 검사는 셋이다.

| 스크립트 | 검사 |
| --- | --- |
| `scripts/check_api_docs.py` | 공개 이름이 전부 사용자 문서에 있다 |
| `scripts/check_contracts.py` | 아래 계약표가 존재하는 테스트를 가리킨다 |
| `scripts/check_doc_examples.py` | `README.md`, `docs/api.md`, `capa_example/README.md`의 코드 블록이 컴파일되는 예제 구간이나 설치되는 예제 파일과 같다 |

preflight 판정은 `capa_core/test/hosts`의 손으로 쓴 호스트 스냅샷으로 테스트한다. 스냅샷은 일반 x86 데스크톱, JetPack 6의 Orin, 컨테이너, root로 읽은 RT 커널이다. 같은 디렉터리의 `capture.sh`는 현재 호스트의 파일을 읽어 출력만 하며, 스냅샷 작성 시 참고용이다. 출력에 호스트를 식별 가능한 정보가 있으므로 그대로 커밋하지 않는다.

`colcon test`는 다음도 실행한다.

- C++와 Python의 이름 일치(`test_surface.py`)
- 추적하는 stub과 바인딩의 일치(`test_stub.py`)
- 문서의 yaml 블록 읽기
- fuzz corpus와 위의 문서 검사 셋

`-DCAPA_SANITIZER=thread`(또는 `address,undefined`)는 `capa_core`의 C++ 부분(얇은 래퍼와 시험)을 sanitizer로 빌드한다. Rust core(`libcapa_ffi.so`)는 이 빌드에서 계측되지 않는다. Rust core와 capad의 시험은 `scripts/sanitize.sh address|thread`가 Rust sanitizer로 돌린다.

체인 파일 파서는 libFuzzer로 fuzz한다. `-DCAPA_FUZZER=ON -DCMAKE_CXX_COMPILER=clang++`로 빌드하면 `fuzz_spec`이 libFuzzer와 링크된다. C++ 래퍼는 clang의 `-fsanitize=fuzzer-no-link,address,undefined`로 빌드된다. Rust core는 `scripts/sanitize.sh`와 같은 nightly(그 스크립트의 `toolchain=` 줄을 CMake가 읽는다. `rust-src` 필요)에서 std와 함께 `-Zsanitizer=address`와 SanitizerCoverage로 빌드된다. 그래서 fuzzer는 Rust 파서의 분기와 비교를 보고 입력을 고르고, `unsafe`와 C ABI의 메모리 오류는 ASan이 잡는다. ASan과 libFuzzer의 런타임은 clang이 링크한 실행 파일에 있고 계측된 `libcapa_ffi.so`는 그것을 쓰므로, C++ 컴파일러는 clang이어야 하고 이 빌드는 fuzz에만 쓴다. 실행은 `fuzz_spec -max_total_time=<초> <corpus 디렉터리>`다. 시작 corpus로는 `capa_core/test/fuzz/fuzz_spec_replay_main.cpp`의 `kSeeds`를 파일로 꺼내 쓴다. 일반 빌드의 `fuzz_spec`은 이 seed를 변형해 돌리는 replay `main()`과 링크되고, 파일을 인자로 주면 그 파일을 차례로 돌린다. fuzzer가 남긴 입력을 다시 돌릴 때도 이것을 쓴다.

마감 시험의 결과는 호스트에 capa_edf 모듈이 로드되었는지에 따라 달라진다. 그래서 다섯 단계를 확인하는 시험 프로세스는 시작할 때 `CAPA_EDF_DEVICE`와 `CAPA_EDF_DIR`을 없는 경로로 설정한다(`capa_core/test/edf_test_util.hpp`, `capa_py/test/conftest.py`). 프로세스는 처음 연 장치를 계속 쓰므로, 장치를 바꾸는 시험은 이전 값을 되돌린다. 공유 표를 확인하는 테스트는 `CAPA_EDF_DIR`을 자기 임시 디렉터리로 설정해 다른 프로세스의 job과 섞이지 않게 한다. 모듈 경로는 별도 프로세스인 `test_capa_core_edf`, `test_capa_ros_edf`, `test_edf.py`가 확인한다. 이 시험들은 장치(`CAPA_EDF_DEVICE`, 기본 `/dev/capa_edf`)를 열 수 없으면 `capa-edf:`로 건너뛰고, 다른 프로세스와 겹치지 않도록 `/proc/capa_edf`에서 빈 묶음을 골라 사용한다.

## 계약

C++와 Python이 함께 약속하는 것을 한 행에 하나씩 적고, 그 약속을 확인하는 양쪽 테스트를 함께 적는다. `scripts/check_contracts.py`는 적힌 테스트가 없거나 id가 겹치면 실패한다.

새 약속은 사용자 문서에 적기 전에 이 표에 행부터 만든다.

### 1. 양쪽

| id | 계약 | C++ | Python |
| --- | --- | --- | --- |
| X-001 | CAPA_SPEC이 없으면 bind는 아무것도 하지 않고 빈 report를 반환한다 | `Bind.WithoutASpecItDoesNothing` | `test_bind_without_a_spec_does_nothing` |
| X-002 | bind는 호출한 스레드에 stage를 적용하고 커널에서 되읽는다 | `Bind.PutsTheCallingThreadOnItsStage` | `test_bind_puts_the_calling_thread_on_its_stage` |
| X-003 | 파일에 없는 라벨은 무시하지 않고 거절한다 | `Bind.ATypoIsRefusedNotIgnored` | `test_bind_refuses_an_unknown_label` |
| X-004 | spawn은 스레드에 stage가 적용된 뒤에만 함수를 실행한다 | `Spawn.RunsTheFunctionOnlyAfterTheThreadIsSet` | `test_spawn_runs_the_function_after_the_thread_is_set` |
| X-005 | 거절된 spawn은 호출자에게 거절을 반환하고 함수를 실행하지 않는다 | `Spawn.ARefusalReachesTheCallerAndTheFunctionNeverRuns` | `test_spawn_raises_the_refusal_and_never_runs_the_function` |
| X-006 | children=reset이면 자식은 SCHED_OTHER로, inherit이면 부모 정책으로 시작한다 | `Rt.ChildrenFollowTheDeclaredPolicy` | `test_children_follow_the_declared_policy` |
| X-007 | 아무것도 요청하지 않는 Options는 판정까지 포함해 아무것도 하지 않는다 | `Rt.ApplyCheckedIsANoOpForOptionsThatAskNothing` | `test_an_empty_request_is_a_no_op` |
| X-008 | 다르게 해석될 요청은 잘라 맞추지 않고 거절한다 | `Rt.ValidateRejectsReinterpretableCombos` | `test_an_out_of_range_priority_is_rejected` |
| X-009 | preflight가 Fail한 요청은 스레드를 건드리기 전에 거절한다 | `Rt.ApplyCheckedRefusesWhatPreflightFails` | `test_a_cpu_this_host_does_not_have_is_refused` |
| X-010 | 한 stage는 살아 있는 스레드 하나가 점유한다. 점유한 스레드는 다시 적용 가능하고, 종료되면 해제된다 | `Spec.OneStageIsHeldByOneLiveThread` | `test_one_stage_is_held_by_one_live_thread` |
| X-011 | stage는 노드 전체 이름과 라벨로 찾고, 없는 라벨은 거절한다 | `Spec.LookupByNodeRejectsAnUnknownLabel` | `test_a_stage_is_looked_up_by_node_and_label` |
| X-012 | external stage는 적용하는 진입점 전부가 거절한다 | `Chain.AnExternalStageIsRefusedByBothEntryPoints` | `test_an_external_stage_is_refused` |
| X-013 | verify는 선언에서 벗어난 스레드를 Fail로 본다 | `Chain.VerifySeesADriftAwayFromTheDeclaration` | `test_verify_sees_a_drift_away_from_the_declaration` |
| X-014 | verify_process는 stage를 점유한 스레드와 inherit 자식을 설명하고 나머지를 보고한다 | `Chain.VerifyProcessNamesOnlyTheThreadsTheFileCannotExplain` | `test_verify_process_names_only_threads_the_file_cannot_explain` |
| X-015 | flux bind로 선언한 stage는 첫 콜백 전에 그룹의 자식 스레드에 적용된다 | `Chain.DeclaredStagesReachTheirThreads` | `test_bind_reaches_the_group_child` |
| X-016 | flux에 넘긴 stage는 함께 넘긴 노드를 가리켜야 한다 | `ScheduleStage.RejectsAStageWhoseNodeIsNotTheNodeHandedOver` | `test_a_stage_must_name_the_node_and_its_unit` |
| X-017 | 어느 자식도 맡지 않는 그룹의 선언은 spin이 거절한다 | `Schedule.ScheduleRejects` | `test_a_declaration_for_an_unserved_unit_is_refused` |
| X-018 | 권한이 허용하는 RT 정책은 flux 자식 스레드에 실제로 적용된다 | `Schedule.ScheduleFifoMatchesPreflight` | `test_a_granted_policy_reaches_the_child` |
| X-019 | 다른 프로세스는 어느 스레드가 stage를 점유했는지 보고, 점유한 프로세스가 종료되면 사라진다 | `Record.AnotherProcessSeesTheStageAThreadHolds` | `test_another_process_sees_the_stage_a_thread_holds` |
| X-020 | 데몬이 match하는 stage는 apply_checked와 bind가 거절한다 | `Bind.AMatchedStageIsRefused` | `test_a_matched_stage_is_refused` |
| X-022 | 파일 전체의 preflight는 hard stage와 격리 CPU가 housekeeping CPU를 남기지 않으면 실패한다 | `Hosts.HousekeepingFailsWhenNothingIsLeft` | `test_preflight_of_a_file_fails_a_host_left_without_housekeeping` |
| X-023 | window를 준 verify는 스레드와 그 CPU의 카운터를 더하고, 주지 않으면 읽지 않는다 | `Verify.AWindowReadsTheThreadsAndItsCpusCounters` | `test_verify_with_a_window_reads_counters` |
| X-024 | Info finding은 적용을 막지 않는다. 일반 호스트에서 hard 요청은 지연에 영향을 주는 finding으로만 거절된다 | `Hosts.AStockHostRefusesAHardChainOnlyForLatencyFindings` | `test_informational_findings_never_block_a_hard_request` |
| X-025 | bind_declared는 파일이 선언한 stage만 적용하고, 선언이 없으면 아무것도 적용하지 않고 없음을 반환한다 | `Bind.BindDeclaredBindsOnlyWhatTheFileDeclares` | `test_bind_declared_binds_only_what_the_file_declares` |
| X-026 | 파일은 이름 없는 그룹을 그것이 가진 구독으로 고르고, 그룹의 순서와 무관하다 | `Container.DeclaredFindsTheGroupByWhatItHolds` | `test_declared_finds_the_group_by_what_it_holds` |
| X-027 | flux bind_declared는 구독을 가진 그룹을 맡은 스레드에 stage를 적용한다 | `Container.BindDeclaredReachesTheGroupThatHoldsTheSubscription` | `test_bind_declared_reaches_the_node_unit` |
| X-028 | match의 arg는 cmdline 원소 하나와 정확히 같아야 한다 | `Spec.AMatchNamesAnInterruptOrAProcessAndThread` | `test_a_match_names_a_process_by_one_argument` |
| X-029 | 권한이 없으면 bind는 capad에 요청하고 최대 5 s 기다린다. capad가 적용하지 않으면 거절한다 | `Bind.WithoutPermissionTheThreadAsksCapadAndIsRefusedWithoutAnAnswer` | `test_bind_without_permission_asks_capad_and_is_refused_without_an_answer` |
| X-030 | 체인은 맨 위 `capa` 아래 `chains`에서 읽고, 맨 위 `orma`는 읽지 않고 건너뛴다. 맨 위가 `chains`인 v2 파일은 옮기라는 오류로 거절한다 | `Spec.ChainsSitUnderCapaBesideOrmasRules` | `test_chains_sit_under_capa_beside_ormas_rules` |
| X-031 | DeadlineScope 안에서 스레드는 마감까지 남은 시간에 따른 우선순위로 실행되고, 끝나면 stage의 우선순위로 돌아온다 | `Deadline.AScopeRunsTheThreadByTheTimeLeft` | `test_a_deadline_scope_runs_the_thread_by_the_time_left` |
| X-032 | 마감이 있는 stage가 적용되지 않은 스레드에서 DeadlineScope는 아무것도 하지 않는다 | `Deadline.AScopeDoesNothingWithoutAStageThatHasADeadline` | `test_a_deadline_scope_does_nothing_on_an_unbound_thread` |
| X-033 | 프레임의 순서를 정할 수 없는 deadline_ms 선언은 파일을 읽을 때 거절한다 | `Deadline.TheFileRefusesWhatWouldNotOrderFrames` | `test_the_file_refuses_a_deadline_that_would_not_order_frames` |
| X-034 | 마감이 있는 stage에 bind한 그룹의 flux 콜백은 노드 코드 없이 프레임의 header stamp로 연 DeadlineScope 안에서 실행된다 | `DeadlineHook.AFluxCallbackRunsAtThePriorityItsFramesStampGives` | `test_a_flux_callback_runs_at_the_priority_its_frames_stamp_gives` |
| X-035 | stamp가 있는 프레임이 없는 flux 콜백은 stage의 우선순위로 실행되고 unstamped가 센다 | `DeadlineHook.AFrameWithoutAStampRunsAtTheStagesPriorityAndIsCounted` | `test_a_frame_without_a_stamp_runs_at_the_stages_priority_and_is_counted` |
| X-036 | Join의 콜백은 입력 중 가장 오래된 stamp로 실행된다 | `DeadlineHook.AJoinRunsByItsOldestStamp` | `test_a_join_runs_by_its_oldest_stamp` |
| X-037 | 우선순위가 같고 CPU를 공유하는 마감 stage끼리 이어진 것은 같은 deadline_group을 받고, 번호는 파일만으로 정해진다 | `Deadline.StagesThatCompareDeadlinesShareAGroupNumber` | `test_stages_that_compare_deadlines_share_a_group_number` |
| X-038 | /dev/capa_edf가 없고 묶음이 CPU 하나가 아니면 마감 stage의 bind는 deadline-order Info를 내고, 스레드가 다섯 단계를 직접 설정한다 | `Deadline.WithoutTheModuleTheThreadSetsItsOwnLevels` | `test_without_the_module_the_thread_sets_its_own_levels` |
| X-039 | 마감 stage와 CPU를 공유 가능한 다른 RT stage가 그 stage의 `priority` 아래 6단계에 있으면 파일을 읽을 때 거절한다 | `Deadline.NoOtherStageSitsInTheBandBelowADeadlineStage` | `test_no_other_stage_sits_in_the_band_below_a_deadline_stage` |
| X-040 | Join의 latest 입력은 flux 콜백의 age를 정하지 않고, 소비한 입력의 stamp가 0이면 stamp가 없는 콜백이다 | `DeadlineHook.AJoinsLatestInputDoesNotSetTheAge` | `test_a_joins_latest_input_does_not_set_the_age` |
| X-041 | 0인 stamp는 가장 오래된 stamp가 아니라 stamp가 없는 것이다 | `Deadline.AStampOfZeroIsNoStamp` | `test_a_stamp_of_zero_is_no_stamp` |
| X-042 | 마감이 지난 채 시작한 flux 콜백은 stage의 우선순위로 실행되고 late가 세며, 콜백은 deadline_left로 그것을 본다 | `DeadlineHook.ACallbackPastItsDeadlineIsCountedAndSeesItsTimeLeft` | `test_a_callback_past_its_deadline_is_counted_and_sees_its_time_left` |
| X-043 | deadline_left는 이 스레드에서 가장 안쪽에 열린 DeadlineScope의 left이고, 열린 scope가 없으면 비어 있다 | `Deadline.DeadlineLeftIsTheInnermostOpenScopesLeft` | `test_deadline_left_is_the_innermost_open_scopes_left` |
| X-044 | 커널이 다시 올리기를 거절하면 스레드는 그 자리에 남고 다음 scope가 다시 시도한다. refused_raises가 세고, 그동안 verify의 deadline-raise가 Warn이다 | `Deadline.ARefusedRaiseIsRetriedByTheNextScope` | `test_a_refused_raise_is_retried_by_the_next_scope` |
| X-045 | age와 stamp는 범위 끝에서 넘치지 않는다 | `Deadline.AgesAndStampsAtTheEndsOfTheirRangesDoNotOverflow` | `test_ages_at_the_ends_of_their_range_do_not_overflow` |
| X-046 | 열린 DeadlineScope 안에서 bind와 apply_checked(stage)는 InvalidArgument로 거절한다 | `Deadline.BindingInsideAnOpenScopeIsRefused` | `test_binding_inside_an_open_scope_is_refused` |
| X-047 | 마감 stage의 flux 콜백 훅이 거절되면 그 그룹의 스레드에 stage를 적용하지 않는다 | `DeadlineHook.ARefusedCallbackHookLeavesTheGroupUnbound` | `test_a_refused_callback_hook_leaves_the_group_unbound` |
| X-048 | 등록을 거절한 장치에서 마감 stage는 deadline-order Warn을 내고 다섯 단계로 동작하며, deadline_order_fallbacks에 세지 않는다 | `Deadline.ARefusedRegistrationLeavesTheThreadOnItsOwnLevels` | `test_a_refused_registration_leaves_the_thread_on_its_own_levels` |
| X-049 | 마감 묶음의 stage가 고정한 CPU를 합친 수가 deadline_group_cpus이고, 묶음이 없거나 cpus가 없는 stage가 있으면 0이다 | `Deadline.AGroupCountsTheCpusItsStagesPin` | `test_a_group_counts_the_cpus_its_stages_pin` |
| X-050 | 묶음이 CPU 하나가 아니면 마감 stage의 bind는 deadline-order의 판정을 바꾸지 않고 detail에 묶음의 CPU 수를 더한다 | `Deadline.ABindSaysWhenItsGroupRunsOnSeveralCpus` | `test_a_bind_says_when_its_group_runs_on_several_cpus` |
| X-051 | 파일 전체의 preflight는 stage가 둘 이상인 마감 묶음이 CPU 여럿에 걸치면 묶음마다 deadline-group-cpus로 stage와 CPU를 보고한다. stage가 여섯 이상이면 Warn, 아니면 Info다 | `Hosts.ADeadlineGroupOnSeveralCpusIsNamedWithItsStages` | `test_preflight_names_a_deadline_group_on_several_cpus` |
| X-052 | 쓸 수 있는 capa_edf 장치가 있으면 마감 stage의 bind는 모듈에 등록하고(deadline-order Ok `capa_edf group N, top T`), 스레드는 job이 없을 때 T + 1, job 하나일 때 T로 실행되며, `left()`는 커널이 반환한 값이다. 마감이 지난 job은 모듈이 세고, 스레드가 끝나면 등록이 해제된다 | `EdfModule.ABoundDeadlineStageRegistersAndLeavesWhenItsThreadEnds` | `test_a_bound_deadline_stage_is_a_job_of_the_module` |
| X-053 | /dev/capa_edf가 없고 묶음이 CPU 하나이면 마감 stage의 bind는 deadline-order Ok를 내고, job들은 공유 표로 마감 순서대로 실행된다. 마감이 가장 이른 job은 `priority`의 1 아래다 | `Deadline.TheSharedTableRunsManyJobsInTheExactOrder` | `test_on_one_cpu_a_shared_table_orders_the_jobs` |
| X-054 | 공유 표를 열지 못하면 마감 stage의 bind는 이유를 담은 deadline-order Warn을 내고, 스레드가 다섯 단계를 직접 설정한다 | `Deadline.WithoutASharedTableTheThreadSetsItsOwnLevels` | `test_on_one_cpu_a_shared_table_orders_the_jobs` |
| X-055 | 공유 표의 파일이 삭제되면 이미 연결된 스레드는 1초 안의 다음 job부터 새 파일의 표로 이동한다 | `Deadline.ThreadsOfARemovedSharedTableJoinTheNewOne` | `test_a_removed_shared_table_is_replaced` |

### 2. 의도한 차이

이 표에서는 테스트 칸 한쪽만 `-`가 가능하다. 이유는 `docs/api.md` 7절에 있다.

| id | 계약 | C++ | Python |
| --- | --- | --- | --- |
| S-001 | spawn은 C++에서 std::thread, Python에서 시작된 threading.Thread를 반환한다 | `Spawn.RunsTheFunctionOnlyAfterTheThreadIsSet` | `test_spawn_runs_the_function_after_the_thread_is_set` |
| S-002 | 그룹이 노드의 것인지는 C++만 확인한다 | `ScheduleStage.RejectsAGroupOfAnotherNode` | - |
| S-003 | Python에서 group=None은 노드 단위(add_node에 준 노드)를 뜻한다 | - | `test_a_node_child_runs_where_it_was_declared` |
| S-004 | capa.flux.apply_checked는 Options와 Stage를 함수 하나가 받는다 | - | `test_a_stage_reaches_the_group_child` |
| S-005 | Python의 flux bind_declared는 노드 단위 하나에 적용하고, 그 스레드에 stage가 둘이면 거절한다 | - | `test_bind_declared_refuses_two_stages_on_the_node_thread` |
| S-006 | `on_callback`이 없는 executor를 C++는 컴파일하지 않고 Python은 `TypeError`로 거절한다 | - | `test_bind_needs_an_executor_with_on_callback` |
| S-007 | Python DeadlineScope는 들어간 스레드의 상태다. 다른 스레드의 `__exit__`는 `RuntimeError`이고, 다른 스레드에서 사라지면 어느 스레드도 바꾸지 않는다 | - | `test_a_scope_ended_on_another_thread_leaves_both_threads_alone` |
