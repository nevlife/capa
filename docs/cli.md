# `capa` 명령

`capa` 명령은 체인 파일을 이 호스트에서 판정하고, 각 stage를 어느 스레드가 점유했는지와 그 스레드가 선언대로 실행되는지를 보여 준다. 출력에 나오는 finding의 뜻과 조치도 설명한다.

- 읽기만 한다. 읽는 것은 파일, bind한 프로세스들이 남긴 기록, `/proc`이다.
- ROS와 데몬 없이 실행된다. 보고 대상 프로세스는 이 명령의 실행을 감지하지 않는다.
- `capa_py`가 `bin/`에 설치한다.

파일은 인자로 주고, 인자가 없으면 `CAPA_SPEC`을 사용한다.

| 종료 코드 | `check` | `status` |
| --- | --- | --- |
| 0 | 거절될 stage가 없다 | 실패가 없다 |
| 1 | 파일을 읽지 못했거나, 규칙을 어겼거나, 거절될 stage가 있거나, 파일 전체가 이 호스트에서 실패한다 | 파일을 읽지 못했거나, 규칙을 어겼거나, 실패가 있다 |
| 2 | 인자 오류 또는 파일 미지정 | 인자 오류 또는 파일 미지정 |

표의 판정 칸과 finding 목록은 `Ok`, `Warn`, `Fail` finding으로만 정한다. `Unknown` finding(읽지 못한 소스, 파일이 선언하지 않은 항목)과 `Info` finding(아무것도 막지 않는 사실)은 제외한다. `-v`를 주면 finding을 전부 보여 준다. `--json`은 finding을 항상 전부 출력한다.

## `capa check [FILE] [-v] [--json]`

`check`는 파일을 읽고, 파일이 규칙을 어기면 실패한다. 이어서 capa가 적용하는 stage마다 `preflight`를 실행하고, 그 결과를 stage의 strictness에 따라 판정한다.

```text
$ capa check chain.yaml
chain.yaml: the rules hold
STAGE              CHAIN      SCHEDULING      HOST            FINDINGS
-----------------  ---------  --------------  --------------  ---------------------------------
/cam/grab          camera     fifo 70 cpus 2  warn (soft)     rt-throttle, cpu-isolation
/control/loop      camera     fifo 90 cpus 3  refused (hard)  policy-permission, rt-throttle
```

- `refused`는 `apply_checked`가 거절할 stage다. `Fail`이 있거나, hard 체인에 `Warn`이 있는 경우다.
- external stage는 판정하지 않으므로 SCHEDULING이 `external`, HOST가 `-`다.
- 권한 판정(`policy-permission`)은 `check`를 실행한 셸 기준이다. 실제로 bind하는 프로세스는 한도가 다를 가능성이 있다.

표 아래 "the file on this host"에는 `preflight(spec)`의 Warn과 Fail finding이 나온다. stage 하나만으로는 보이지 않는 문제들이다. 예: stage보다 위에서 실행되는 선언되지 않은 RT 스레드, stage CPU의 SCHED_DEADLINE 태스크, housekeeping에 남는 CPU가 없는 경우. 여기서 Fail이 나오면 `check`는 1로 종료된다.

## `capa status [FILE] [-v] [-w SEC] [--json]`

`status`는 파일의 stage마다 한 줄을 출력한다. 파일에 없지만 어떤 스레드가 점유한 stage도 하나마다 한 줄을 더 출력한다.

```text
$ capa status chain.yaml
STAGE        PID      TID      STATE     DETAIL
-----------  -------  -------  --------  ------------------------------
/dds/listen  -        -        external  not set by capa; verify(stage, tid) checks it
/cam/grab    1025542  1025556  FAIL      observed-priority
/ctl/loop    -        -        unbound   no live thread holds this stage
```

| STATE | DETAIL | 뜻 |
| --- | --- | --- |
| `ok` | `-` | 점유한 스레드가 선언대로 실행된다(`verify`) |
| `warn` / `FAIL` | finding 이름 | `verify`가 선언과 다른 점을 찾았다 |
| `unbound` | `no live thread holds this stage` | 이 stage를 점유한 살아 있는 스레드가 없다 |
| `external` | `not set by capa; verify(stage, tid) checks it` | capa가 적용하지 않는 stage다 |
| `FAIL` | `held by N threads (pid/tid, ...)` | 두 프로세스가 한 stage를 점유했다. 프로세스 안의 검사로는 보이지 않는다 |
| `warn` | `held, but not in this file` | 이 파일이 선언하지 않은 stage를 살아 있는 스레드가 점유했다 |

데몬 `capad`가 적용한 stage는 capad가 적용한 스레드의 pid와 tid로 나온다(`docs/daemon.md`).

표 아래에는 stage를 점유한 프로세스마다 `verify_process`의 결과가 나온다. 목록에 나오는 것은 다음과 같다.

- stage를 점유하지 않았고 inherit stage의 자식도 아닌 RT 스레드
- io_uring 도우미 스레드
- hard stage의 CPU에 남은 reset 자식

그다음 "the host now, for the stage cpus"에는 `preflight(spec)`의 결과와, CPU를 고정한 stage마다 `preflight`의 호스트 finding을 다시 읽은 결과가 나온다.

- preflight는 stage를 bind할 때 한 번만 실행된다. 그 뒤에 irqbalance, 전력 데몬, CPU offline이 호스트 설정을 바꿀 가능성이 있다.
- `status`를 실행한 셸에 관한 finding은 제외한다. `policy-permission`, `priority-order`, `memory-lock`, `cpuset`, `cgroup-cpu`, `cgroup-memory`, `secure-exec`, `bind-now`다.
- 여기서 Fail이 나오면 `status`는 1로 종료된다.

`-w SEC`를 주면 `verify`가 stage를 점유한 스레드의 카운터와 그 CPU의 인터럽트와 softirq를 SEC 간격으로 두 번 읽는다(`api.md` 4절). 스레드를 하나씩 차례로 측정하므로 스레드마다 SEC만큼 걸린다.

## `capa explain [FINDING ...] [--json]`

`explain`은 `check`와 `status`가 출력하는 finding의 뜻(`meaning`), 생기는 이유(`cause`), 확인할 명령(`look`), 고치는 방법(`fix`)을 보여 준다. 파일을 읽지 않고, 이 호스트의 값은 finding의 `detail`에 있다.

```text
$ capa explain irq-affinity
irq-affinity
  meaning  Which device interrupts can land on the stage's cpus.
  cause    Their affinity includes the cpus. An interrupt handler goes before every thread, real-time or not.
  look     cat /proc/irq/IRQ/effective_affinity_list
           cat /proc/interrupts
           capa status FILE -w 5   # cpu-interrupts: how many came in 5 s
  fix      [root] Write other cpus to /proc/irq/IRQ/smp_affinity_list. Gone at reboot.
```

- 명령의 `CPU`, `IRQ`, `PID`, `TID`, `FILE`은 finding의 `detail`에 있는 번호와 체인 파일로 바꿔 쓴다.
- `look`의 명령은 읽기만 한다. `[root]`가 있는 조치에는 관리자 권한이 필요하다.
- 이름을 주지 않으면 모든 finding의 이름과 뜻을 출력한다.
- 모르는 이름을 주면 stderr에 가능한 이름을 출력하고 종료 코드 2로 끝난다.
- `--json`은 `ok`와 `findings`(`id`, `meaning`, `cause`, `look`의 목록, `fix`의 목록)를 출력한다. `fix`의 원소는 `do`(조치)와 `root`(관리자 권한이 필요하면 `true`)다. 모르는 이름이면 `error.kind`가 `"unknown-finding"`이고 `known`에 가능한 이름이 있다.

## JSON 출력

`--json`은 표 대신 JSON 객체 하나를 stdout에 한 줄로 출력한다. 종료 코드는 표를 출력하는 경우와 같다. `-v`는 영향이 없다.

`check`와 `status`에 공통인 키는 다음과 같다.

| 키 | 값 |
| --- | --- |
| `command` | `"check"` 또는 `"status"` |
| `file` | 읽은 파일. 파일을 지정하지 않았으면 `null` |
| `ok` | 종료 코드가 0이면 `true` |
| `error` | 오류로 끝난 경우에만 있다. `kind`와 `message`를 담고, 이 경우 아래 키는 없다 |
| `stages` | stage의 목록 |
| `host` | 파일 전체의 호스트 finding. `ok`, `unknown`, `findings`를 담는다 |

| `error.kind` | 뜻 | 종료 코드 |
| --- | --- | --- |
| `no-file` | 파일을 지정하지 않았다 | 2 |
| `spec` | 파일을 읽지 못했거나 파일이 규칙을 어겼다 | 1 |
| `failed` | 파일을 읽은 뒤 실패했다 | 1 |

명령줄 인자 오류는 `--json`이 있어도 stderr에 사용법으로 출력되고 종료 코드는 2다.

### finding

`findings`의 원소는 다음과 같다.

| 키 | 값 |
| --- | --- |
| `id` | finding 이름([api.md](api.md) 4절) |
| `verdict` | `"Ok"`, `"Warn"`, `"Fail"`, `"Unknown"`, `"Info"` |
| `detail` | 설명 |
| `expected` | 파일이 선언한 값. 비교할 값이 있는 finding에만 있다 |
| `actual` | 스레드에서 읽은 값. 비교할 값이 있는 finding에만 있다 |

- `findings` 옆의 `unknown`은 `Unknown` finding의 수다. `verdict`와 `state`는 `Unknown`을 제외하고 정하므로, `ok`여도 `unknown`이 0이 아니면 확인하지 못한 항목이 있다.
- 검사하지 않은 stage(external, unbound 등)는 `unknown`과 `findings`가 `null`이다.
- `expected`와 `actual`은 `status`의 `observed-policy`, `observed-priority`, `observed-cpus`, `observed-children`에 있다. 파일이 선언하지 않은 항목에는 `expected`가 없다. 마감이 있는 stage의 priority는 범위이므로 `expected` 없이 `detail`에만 적는다. 검사하는 동안 스레드의 값이 바뀌었거나 값을 읽지 못했으면 둘 다 없다.

### `check`의 stage

| 키 | 값 |
| --- | --- |
| `stage` | 표의 STAGE와 같은 이름 |
| `node`, `group`, `name` | 파일에 선언한 값. 선언하지 않았으면 빈 문자열 |
| `chain` | 처음 선언한 체인 |
| `strictness` | `"hard"` 또는 `"soft"` |
| `declared` | `policy`, `priority`, `cpus`, `children`, `deadline_ms`. external stage는 `expect_priority`. 선언하지 않은 값은 `null` |
| `verdict` | `"ok"`, `"warn"`, `"refused"`, `"external"` |
| `unknown`, `findings` | `preflight`의 결과 |

### `status`의 stage

| 키 | 값 |
| --- | --- |
| `stage`, `node`, `group`, `name` | `check`와 같다 |
| `in_file` | 파일이 선언한 stage면 `true` |
| `pid`, `tid` | 점유한 스레드. 하나가 아니면 `null` |
| `holders` | 점유한 스레드 전부의 `pid`와 `tid` |
| `state` | `"ok"`, `"warn"`, `"fail"`, `"unbound"`, `"external"` |
| `detail` | `verify`를 실행하지 않은 이유. 실행했으면 `null` |
| `unknown`, `findings` | `verify`의 결과 |

`status`에는 `-w`의 값 `window_s`와, stage를 점유한 프로세스마다 `verify_process`의 결과를 담은 `processes`(`pid`, `ok`, `unknown`, `findings`)도 있다.
