# capa_example

capa로 스레드 스케줄링을 적용하는 C++ 예제다. Python은 GIL과 GC 때문에 지연에 상한이 없어서 RT 대상이 아니다.

예제 체인은 두 프로세스로 이루어진다. `image_pub`(노드 `/capa_image_pub`)이 flux 토픽 `image`에 초당 30 프레임을 발행하고, `chain`(노드 `/capa_stage`)이 그것을 구독한다. 터미널 둘에서 차례로 실행한다.

```bash
export CAPA_SPEC=$(ros2 pkg prefix capa_example)/share/capa_example/config/perception_to_control.yaml
ros2 run capa_example preflight
ros2 run capa_example image_pub
```

```bash
export CAPA_SPEC=$(ros2 pkg prefix capa_example)/share/capa_example/config/perception_to_control.yaml
ros2 run capa_example chain
```

`chain`은 1초마다 지금까지 받은 프레임 수와, stage를 적용한 스레드의 정책(SCHED_FIFO는 1)과 우선순위를 출력한다.

```text
[INFO] [...] [capa_stage]: seen 30  this thread policy 1 priority 70
```

## preflight, 적용 전 판정

커널은 deadline 준수가 불가능한 호스트에서도 스케줄 요청을 받아들인다. `preflight()`는 아무것도 바꾸기 전에 이 호스트가 스케줄을 감당 가능한지 판정한다. 판정 근거는 커널이 보고하는 값(rlimit, `/proc`, `/sys`)이다.

예제 `preflight`는 `chain`이 적용할 stage를 체인 파일에서 읽어 그 값(FIFO 70, CPU 2)과 체인의 strictness로 판정한다.

```cpp doc:preflight
capa::Result<const capa::Stage *> stage = spec->stage("/capa_stage", "work");
if (!stage) {
  std::fprintf(stderr, "%s\n", stage.error().what.c_str());
  return EXIT_FAILURE;
}
const capa::Options & opts = (*stage)->opts;  // 파일의 값: CPU 2에서 FIFO 70
const capa::Result<capa::Report> report = capa::preflight(opts, 0, (*stage)->strict);
```

- 두 번째 인자 `control_priority`가 0이면 `priority-order` 검사는 `Unknown`이다. 실행되지 않은 검사가 통과로 보이지 않게 하기 위해서다. 체인 파일로 적용하는 `bind`는 순서를 파일을 읽을 때 검사하므로 이 값을 쓰지 않는다.
- `Fail`이 있으면 `preflight`는 종료 코드 1로 끝난다.

| 판정 | 뜻 | soft | hard |
| --- | --- | --- | --- |
| `Fail` | 요청을 적힌 대로 적용 불가능하다 | 거절 | 거절 |
| `Warn` | 적용은 가능하지만 호스트가 지연에 상한을 두도록 설정되지 않았다 | 보고만 한다 | 거절 |

## chain, 스레드당 한 줄

체인은 여러 프로세스에 걸쳐 있어서, 어느 노드도 자기 설정이 지켜야 할 순서를 혼자서는 확인 불가능하다. 그래서 스케줄은 파일 하나에 적고, 각 노드는 자기 스레드가 어느 stage인지만 지정한다.

```cpp doc:chain
capa::Result<void> bound = capa::flux::bind(ex, *node, node->group(), "work");
```

group을 맡은 자식 스레드는 첫 콜백 전에 stage를 자기에게 적용한다. 거절되면 spin이 이유와 함께 종료되고 `chain`은 종료 코드 1로 끝난다. `CAPA_SPEC`이 없으면 아무것도 등록하지 않는다.

파일은 `config/perception_to_control.yaml`이다.

```yaml doc:config/perception_to_control.yaml
capa:
  chains:
    image_to_stage:
      target: soft
      stages:
        - node: /capa_image_pub
          external: true
          expect_priority: 0
        - node: /capa_stage
          group: work
          policy: fifo
          priority: 70
          cpus: [2]
```

- `external` stage는 capa가 적용하지 않는 스레드다. capa는 이 스레드에 `verify()`만 실행한다. `expect_priority: 0`은 RT가 아닌 스레드라는 뜻이다.
- 파일 규칙은 `docs/api.md` 2절에, `children`(자식)은 3절에 있다.

`chain`을 root가 아닌 사용자로 실행하려면 `RLIMIT_RTPRIO`가 70 이상이어야 한다(`docs/api.md` 10절 "권한"). 한도가 모자라면 `preflight`가 `policy-permission` Fail로 먼저 알려 준다. 한도 없이 `chain`을 실행하면 capad에 적용을 요청하고 5 s 기다린 뒤 거절된다(`docs/daemon.md`). CPU 2가 없는 호스트에서는 파일의 `cpus`를 바꾼다.
