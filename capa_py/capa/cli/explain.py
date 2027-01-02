"""What each finding means, where it comes from, how to look at it and what changes it.

Text only: the verdict is capa_core's, and a finding's own `detail` has this host's values. test_cli
holds this against every finding id in capa_core.
"""

# In the commands: CPU, IRQ, PID and TID stand for a number from the finding's detail.


def _entry(meaning, cause, look, *fixes):
    """`look` commands only read. A fix is (what to do, whether it takes root)."""
    return {
        "meaning": meaning,
        "cause": cause,
        "look": look,
        "fix": [{"do": do, "root": root} for do, root in fixes],
    }


ROOT, USER = True, False
_BOOT = "takes effect at the next boot"

FINDINGS = {
    # What the thread may ask for.
    "policy-permission": _entry(
        "Whether this process may use the real-time priority the stage declares.",
        "RLIMIT_RTPRIO is below the priority and the process has no CAP_SYS_NICE. `capa check` "
        "judges the shell it runs in; the process that binds may have another limit.",
        ["ulimit -r", "grep 'realtime priority' /proc/PID/limits"],
        (
            "Raise the limit: `rtprio` in /etc/security/limits.d (log in again), or LimitRTPRIO= in "
            "the systemd unit.",
            ROOT,
        ),
        ("Not setcap cap_sys_nice: the loader then drops LD_PRELOAD (see secure-exec).", USER),
    ),
    "priority-order": _entry(
        "Whether the priority stays below the control loop's.",
        "Unknown in `capa check`: it passes no control priority. The order between the stages of a "
        "file is checked by the file rules instead, so there is nothing to do.",
        ["capa check FILE"],
        ("Only for a caller of preflight() that passes control_priority: declare it higher.", USER),
    ),
    "priority-band": _entry(
        "Whether the priority is 99, where the kernel's own watchdog and stopper work runs.",
        "The stage declares priority 99.",
        ["grep priority FILE"],
        ("Declare a priority below 99.", USER),
    ),
    # The cpus of the stage.
    "cpu-online": _entry(
        "Whether the declared cpus exist and are online.",
        "The file was written for another machine, or a cpu was taken offline.",
        ["cat /sys/devices/system/cpu/online"],
        ("Correct `cpus` in the chain file.", USER),
        ("Bring it back: write 1 to /sys/devices/system/cpu/cpuCPU/online.", ROOT),
    ),
    "cpu-isolation": _entry(
        "Whether the scheduler keeps other tasks off the stage's cpus.",
        "The cpus are not in isolcpus, nohz_full or an isolated cpuset partition, so other tasks run "
        "there too. A SCHED_FIFO stage still goes before normal tasks; what is left is the cache "
        "they share and the kernel work they cause.",
        [
            "cat /sys/devices/system/cpu/isolated",
            "cat /sys/fs/cgroup/cpuset.cpus.isolated",
            "ps -eLo psr,cls,rtprio,pcpu,comm --sort=-pcpu | head -30",
        ],
        (f"Boot with isolcpus=CPU,... or nohz_full=CPU,...; {_BOOT}.", ROOT),
        ("Or make an isolated cpuset partition for them.", ROOT),
    ),
    "cpuset": _entry(
        "Whether the process's cgroup allows the declared cpus.",
        "A container's cpuset or systemd's AllowedCPUs= leaves them out (Fail), or a cpuset "
        "partition is marked invalid and isolates nothing (Warn).",
        ["cat /proc/PID/cgroup", "cat /sys/fs/cgroup/<that path>/cpuset.cpus.effective"],
        ("Give the container the cpus (docker --cpuset-cpus), or change AllowedCPUs=.", ROOT),
        ("Or declare cpus inside the allowed set.", USER),
    ),
    "cpu-governor": _entry(
        "Whether the stage's cpus run at a steady clock.",
        "The cpufreq governor is not `performance`: the clock drops when the cpu is idle and takes "
        "time to come back, so the same work takes longer. On intel_pstate or amd-pstate the "
        "preference decides too: see cpufreq.",
        ["cat /sys/devices/system/cpu/cpuCPU/cpufreq/scaling_governor"],
        (
            "Write `performance` to that file, or `cpupower -c CPU frequency-set -g performance`. "
            "Gone at reboot.",
            ROOT,
        ),
    ),
    "cpufreq": _entry(
        "How fast the clock rises, where the hardware decides it and not the governor.",
        "On intel_pstate or amd-pstate in active mode energy_performance_preference is not "
        "`performance`. Set the governor first (see cpu-governor); on intel_pstate that sets this too.",
        [
            "cat /sys/devices/system/cpu/cpuCPU/cpufreq/scaling_driver",
            "cat /sys/devices/system/cpu/cpuCPU/cpufreq/energy_performance_preference",
        ],
        ("Write `performance` to energy_performance_preference. Gone at reboot.", ROOT),
    ),
    "cpu-idle": _entry(
        "Whether waking the cpu from idle can take over 50 us.",
        "Deep idle states are allowed. The delay is paid at each wakeup after an idle time.",
        ["grep . /sys/devices/system/cpu/cpuCPU/cpuidle/state*/{name,latency,disable}"],
        (
            "Write 1 to cpuidle/stateN/disable of the slow states, or 20 to "
            "power/pm_qos_resume_latency_us of the cpu. Gone at reboot.",
            ROOT,
        ),
        ("Or hold /dev/cpu_dma_latency open with a small value while the chain runs.", ROOT),
    ),
    "cpu-capacity": _entry(
        "Whether the stage sits on slower (efficiency) cores.",
        "The cpu's capacity is below the highest of this machine.",
        ["grep . /sys/devices/system/cpu/cpu*/cpu_capacity"],
        ("Declare cpus of the highest capacity, if the stage needs the speed.", USER),
    ),
    "smt": _entry(
        "Whether another task can run on the other hardware thread of the stage's core.",
        "The SMT sibling is neither isolated nor one of the stage's cpus. A task there shares the "
        "core's pipeline and caches and slows the stage's work, whatever the priorities.",
        ["cat /sys/devices/system/cpu/cpuCPU/topology/thread_siblings_list"],
        ("Keep the sibling free: isolate it, or put nothing there.", ROOT),
        ("Or turn SMT off: write `off` to /sys/devices/system/cpu/smt/control.", ROOT),
    ),
    # What else the kernel runs on those cpus.
    "rcu-offload": _entry(
        "Whether the kernel frees deferred memory (RCU callbacks) on the stage's cpus.",
        "The cpus are in neither rcu_nocbs nor nohz_full.",
        ["cat /proc/cmdline", "cat /sys/devices/system/cpu/nohz_full"],
        (f"Boot with rcu_nocbs=CPU,...; {_BOOT}.", ROOT),
    ),
    "irq-affinity": _entry(
        "Which device interrupts can land on the stage's cpus.",
        "Their affinity includes the cpus. An interrupt handler goes before every thread, real-time "
        "or not.",
        [
            "cat /proc/irq/IRQ/effective_affinity_list",
            "cat /proc/interrupts",
            "capa status FILE -w 5   # cpu-interrupts: how many came in 5 s",
        ],
        ("Write other cpus to /proc/irq/IRQ/smp_affinity_list. Gone at reboot.", ROOT),
    ),
    "irq-managed": _entry(
        "Whether an interrupt there is one that only the kernel may move.",
        "The driver (often NVMe) spreads managed interrupts over all cpus.",
        ["cat /sys/kernel/debug/irq/irqs/IRQ   # as root"],
        (f"Boot with isolcpus=managed_irq,CPU,...; {_BOOT}.", ROOT),
    ),
    "irq-default-affinity": _entry(
        "Where an interrupt that appears later, such as a camera plugged in, will start.",
        "The default mask includes the stage's cpus.",
        ["cat /proc/irq/default_smp_affinity"],
        ("Write a mask without the stage's cpus there before the device is set up.", ROOT),
    ),
    "irqbalance": _entry(
        "Whether a daemon rewrites the interrupt affinities.",
        "irqbalance runs, and undoes a manual change after about 10 s.",
        ["pgrep -a irqbalance"],
        ("Set IRQBALANCE_BANNED_CPULIST to the stage's cpus, or stop the service.", ROOT),
    ),
    "workqueue": _entry(
        "Whether unbound kernel work can run on the stage's cpus.",
        "The workqueue cpumask includes them.",
        ["cat /sys/devices/virtual/workqueue/cpumask"],
        ("Write a mask without the stage's cpus there. Gone at reboot.", ROOT),
    ),
    "kthread-affinity": _entry(
        "Whether kernel threads that are bound to no cpu can run on the stage's cpus.",
        "Their affinity includes the cpus. Most run at normal priority, below a SCHED_FIFO stage.",
        ["ps --ppid 2 -o pid,psr,cls,rtprio,comm"],
        ("Move them with taskset -p, or isolate the cpus at boot.", ROOT),
    ),
    "softlockup-watchdog": _entry(
        "Whether the kernel's lockup detector wakes a thread above priority 99 there every 4 s.",
        "The cpus are in watchdog_cpumask.",
        ["cat /proc/sys/kernel/watchdog /proc/sys/kernel/watchdog_cpumask"],
        ("Leave the stage's cpus out: sysctl kernel.watchdog_cpumask=<other cpus>.", ROOT),
    ),
    # The kernel and the host.
    "rt-throttle": _entry(
        "Whether the kernel takes the cpu away from real-time threads that keep it busy.",
        "sched_rt_runtime_us (950000 of 1000000 by default), or from Linux 6.12 the fair deadline "
        "server. It matters only where real-time threads take nearly the whole cpu.",
        [
            "cat /proc/sys/kernel/sched_rt_runtime_us /proc/sys/kernel/sched_rt_period_us",
            "cat /sys/kernel/debug/sched/fair_server/cpuCPU/runtime   # as root",
        ],
        (
            "sysctl kernel.sched_rt_runtime_us=-1. This also removes the guard: a real-time thread "
            "that never sleeps then hangs its cpu.",
            ROOT,
        ),
    ),
    "kernel-preemption": _entry(
        "Whether the kernel itself can be interrupted nearly everywhere (PREEMPT_RT).",
        "This kernel is not PREEMPT_RT: its longest stretches without preemption have no bound.",
        ["uname -v", "cat /sys/kernel/realtime"],
        ("Install and boot a PREEMPT_RT kernel, if the worst case matters.", ROOT),
    ),
    "preempt-mode": _entry(
        "How soon the kernel lets a woken thread preempt.",
        "The dynamic mode is not `full`. Unknown without root: the mode is in debugfs.",
        ["cat /sys/kernel/debug/sched/preempt   # as root"],
        (f"Boot with preempt=full; {_BOOT}.", ROOT),
    ),
    "sched-ext": _entry(
        "Whether a loaded BPF scheduler decides for the normal-priority threads.",
        "A sched_ext scheduler is enabled. SCHED_FIFO threads are not affected.",
        ["cat /sys/kernel/sched_ext/state /sys/kernel/sched_ext/root/ops"],
        ("Stop the program that loaded it.", ROOT),
    ),
    "clocksource": _entry(
        "Whether reading the time is cheap.",
        "The clocksource is not one user space reads directly, so each clock_gettime enters the "
        "kernel; on hpet or acpi_pm it costs about a microsecond.",
        [
            "cat /sys/devices/system/clocksource/clocksource0/current_clocksource",
            "dmesg | grep -i tsc   # may need root",
        ],
        ("Find why the kernel left the tsc in its log; often firmware or a virtual machine.", ROOT),
    ),
    "virtualization": _entry(
        "Whether this is a virtual machine.",
        "The host schedules the virtual cpus, which nothing inside can see or change.",
        ["systemd-detect-virt"],
        ("Measure latency on the real machine.", USER),
    ),
    "power-policy": _entry(
        "What may change clocks, governors or online cpus after the check.",
        "A power daemon, a firmware profile or Jetson's nvpmodel is there.",
        ["pgrep -a 'power-profiles|tuned|thermald'", "cat /sys/firmware/acpi/platform_profile"],
        ("Fix its profile (powerprofilesctl, tuned-adm, nvpmodel), or stop it.", ROOT),
    ),
    "console": _entry(
        "Whether kernel messages are written to a slow serial console by whoever logs them.",
        "A serial console on a kernel that is not PREEMPT_RT.",
        ["cat /proc/consoles /proc/sys/kernel/printk"],
        (f"Lower it with `dmesg -n 3`, or drop console=tty... from the boot line; {_BOOT}.", ROOT),
    ),
    "audit": _entry(
        "Whether every system call takes the audit path.",
        "auditd runs or the boot line has audit=1. Unknown without either: only root can ask.",
        ["auditctl -s   # as root", "pgrep -a auditd"],
        ("Add the rule `-a never,task`, or boot with audit=0.", ROOT),
    ),
    "taint": _entry(
        "Whether the kernel warned (W) or saw a soft lockup (L) since boot.",
        "Something went wrong in the kernel or a driver earlier.",
        ["cat /proc/sys/kernel/tainted", "dmesg | grep -iE 'warning|lockup'   # may need root"],
        ("Read the log for the cause and reboot before measuring.", ROOT),
    ),
    # Memory.
    "memory-lock": _entry(
        "Whether the process's memory is locked, so that no access has to wait for a page.",
        "VmLck is 0. `capa check` reads its own process, which locks nothing, so it always warns: look "
        "at the running node in /proc.",
        ["grep VmLck /proc/PID/status", "ulimit -l"],
        ("Call mlockall(MCL_CURRENT | MCL_FUTURE) in the node before it binds.", USER),
        ("Raise RLIMIT_MEMLOCK (`memlock` in limits.d, LimitMEMLOCK=) if it is refused.", ROOT),
    ),
    "thp": _entry(
        "Whether huge pages are put together while a thread waits for them.",
        "transparent_hugepage/defrag is `always` (Warn), or enabled is `always` (Info).",
        ["grep . /sys/kernel/mm/transparent_hugepage/{enabled,defrag}"],
        ("Write `madvise` to both. Gone at reboot.", ROOT),
        ("Or call prctl(PR_SET_THP_DISABLE) in the process.", USER),
    ),
    "compaction": _entry(
        "Whether the kernel may move pages that are locked.",
        "vm.compact_unevictable_allowed is 1.",
        ["cat /proc/sys/vm/compact_unevictable_allowed"],
        ("sysctl vm.compact_unevictable_allowed=0", ROOT),
    ),
    "numa-balancing": _entry(
        "Whether the kernel unmaps pages to learn which memory node uses them.",
        "The machine has several NUMA nodes and kernel.numa_balancing is on.",
        ["cat /proc/sys/kernel/numa_balancing /sys/devices/system/node/online"],
        ("sysctl kernel.numa_balancing=0", ROOT),
    ),
    "dirty-limits": _entry(
        "How much unwritten file data can pile up before a writer, such as a log, has to wait.",
        "The limits are a share of the memory and not a size.",
        ["sysctl vm.dirty_ratio vm.dirty_bytes vm.dirty_background_bytes"],
        ("Set vm.dirty_bytes and vm.dirty_background_bytes.", ROOT),
        ("Do not write files from a real-time thread.", USER),
    ),
    # The process.
    "cgroup-cpu": _entry(
        "Whether a cpu quota can stop the normal-priority threads here.",
        "A cgroup above the process has cpu.max set (docker --cpus, CPUQuota=). SCHED_FIFO threads "
        "are not stopped by it.",
        ["cat /sys/fs/cgroup/<path from /proc/PID/cgroup>/cpu.max"],
        ("Remove the quota from the container or the unit.", ROOT),
    ),
    "cgroup-memory": _entry(
        "Whether a memory limit can hold up an allocation, or get the group killed.",
        "memory.high is set above the process, or systemd-oomd runs.",
        ["cat /sys/fs/cgroup/<path from /proc/PID/cgroup>/memory.high", "pgrep -a systemd-oomd"],
        ("Raise or remove memory.high for the chain's processes.", ROOT),
    ),
    "secure-exec": _entry(
        "Whether the loader ignored LD_PRELOAD and LD_LIBRARY_PATH for this process.",
        "The executable has file capabilities (setcap) or is setuid. Preloaded tracers, orma's too, "
        "are then not there, without a message.",
        ["getcap <executable>", "grep -c liborma /proc/PID/maps"],
        ("Remove them with setcap -r, and give the priority through RLIMIT_RTPRIO.", ROOT),
    ),
    "bind-now": _entry(
        "Whether the first call of a library function can run the dynamic linker.",
        "Some libraries are linked without -z now. In `capa check` the process is capa itself.",
        ["tr '\\0' '\\n' < /proc/PID/environ | grep LD_BIND_NOW"],
        ("Start the node with LD_BIND_NOW=1, or link with -z now.", USER),
    ),
    # The file as a whole on this host.
    "housekeeping": _entry(
        "Whether a cpu is left for the kernel and everything else.",
        "Isolated cpus and the cpus of hard stages cover every online cpu.",
        ["cat /sys/devices/system/cpu/online /sys/devices/system/cpu/isolated", "grep cpus FILE"],
        ("Leave at least one cpu out of both.", USER),
    ),
    "foreign-rt-thread": _entry(
        "Which real-time threads the file does not name can go before a stage.",
        "They run at the stage's priority or higher and may use its cpus. The detail names the "
        "first few; the command lists all. Whether one takes much time is not judged.",
        [
            'ps -eLo pid,tid,psr,cls,rtprio,pcpu,comm | awk \'$4=="FF"||$4=="RR"\'',
            "taskset -pc TID",
        ],
        ("Declare it in the file (external or match), so it is known.", USER),
        ("Or move it off the stage's cpus with taskset -pc, or lower it with chrt.", ROOT),
    ),
    "deadline-task": _entry(
        "Whether a SCHED_DEADLINE task, which goes before every SCHED_FIFO stage, can run there.",
        "The detail names it. sugov:N belongs to the schedutil governor.",
        ["ps -eLo tid,psr,cls,comm | grep DLN"],
        ("For sugov:N use the performance governor; else move the task off the cpus.", ROOT),
    ),
    "nohz-single-task": _entry(
        "Whether a nohz_full cpu carries more than one stage.",
        "The timer tick stops only while one task is runnable, so with two the isolation is lost.",
        ["cat /sys/devices/system/cpu/nohz_full", "grep cpus FILE"],
        ("Give each nohz_full cpu one stage.", USER),
    ),
    "deadline-group-cpus": _entry(
        "Whether stages ordered by their deadlines run on different cpus.",
        "The kernel orders threads of equal priority on one cpu only.",
        ["grep -E 'cpus|deadline_ms' FILE"],
        ("Pin the stages of the group to one cpu, if the order matters.", USER),
    ),
    "smt-neighbor": _entry(
        "Whether two real-time stages, one of them hard, share a physical core.",
        "They are on the two hardware threads of one core and slow each other.",
        ["cat /sys/devices/system/cpu/cpuCPU/topology/thread_siblings_list"],
        ("Declare cpus of different cores.", USER),
    ),
    "llc-handoff": _entry(
        "Whether neighbouring stages of a chain are on cpus without a common last-level cache.",
        "Each frame handed over then moves between the caches.",
        ["cat /sys/devices/system/cpu/cpuCPU/cache/index3/shared_cpu_list"],
        ("Declare cpus of one cache group for neighbouring stages, if there is room.", USER),
    ),
    # A thread that holds a stage, against the file.
    "observed-thread": _entry(
        "The thread that holds the stage could not be read.",
        "It ended, or belongs to another user.",
        ["ls /proc/PID/task", "capa status FILE"],
        ("Look at the node's own output for why it ended.", USER),
    ),
    "observed-policy": _entry(
        "Whether the thread runs the declared scheduling policy.",
        "Something changed it after capa set it: chrt, systemd or the node's own code. Unknown: the "
        "file asks for no policy.",
        ["chrt -p TID"],
        ("Find what changes it; restarting the node applies the file again.", USER),
    ),
    "observed-priority": _entry(
        "Whether the thread runs at the declared priority.",
        "As for observed-policy. A stage with deadline_ms may be anywhere in its declared range.",
        ["chrt -p TID"],
        ("Find what changes it; restarting the node applies the file again.", USER),
    ),
    "observed-cpus": _entry(
        "Whether the thread may run only on the declared cpus.",
        "Something changed its affinity: taskset, a cgroup or the node's own code. Unknown: the file "
        "pins no cpu.",
        ["taskset -pc TID"],
        ("Find what changes it; restarting the node applies the file again.", USER),
    ),
    "observed-children": _entry(
        "Whether threads the stage starts drop back to normal priority, as the file says.",
        "The thread's reset-on-fork flag is not what `children` declares.",
        ["chrt -p TID   # SCHED_RESET_ON_FORK"],
        ("Correct `children` in the file, or restart the node to apply it again.", USER),
    ),
    "deadline-raise": _entry(
        "Whether the kernel let the thread go back up after a frame with a far deadline.",
        "RLIMIT_RTPRIO became lower while it ran. Unknown from outside: only the thread's own "
        "process sees it, as in every `capa status`.",
        ["grep 'realtime priority' /proc/PID/limits"],
        ("Find what lowers the limit of the running process.", USER),
    ),
    "deadline-order": _entry(
        "How frames are ordered by their deadlines: exactly, or in five levels.",
        "Reported when a stage with deadline_ms is applied, not by check or status. The capa_edf "
        "module orders them where it is loaded, and a table in /dev/shm where the stages that "
        "compare deadlines share one cpu. Otherwise each thread sets one of five levels itself.",
        ["ls -l /dev/capa_edf /dev/shm/capa_edf.*", "cat /proc/capa_edf"],
        ("Pin the stages to one cpu, and start containers with --pid=host.", USER),
    ),
    "pi-boosted": _entry(
        "Whether the thread runs above its own priority because a higher one waits for its lock.",
        "The two share a mutex with priority inheritance.",
        ["cat /proc/PID/task/TID/stat   # field 18"],
        ("Hold the lock for less time, or do not share it across priorities.", USER),
    ),
    "signals": _entry(
        "Whether a signal handler of the process can run on the real-time thread.",
        "The process catches SIGINT, SIGTERM or SIGCHLD and the thread does not block it.",
        ["grep -E 'SigBlk|SigCgt' /proc/PID/task/TID/status"],
        ("Block them in real-time threads and take them on one normal thread.", USER),
    ),
    "timerslack": _entry(
        "How late the kernel may end a sleep of this thread to save power.",
        "Real-time threads have none. Unknown: another user's thread, or no CAP_SYS_NICE.",
        ["cat /proc/TID/timerslack_ns"],
        ("For a normal thread that must wake on time: prctl(PR_SET_TIMERSLACK, 1).", USER),
    ),
    # Its counters over `capa status -w SEC`.
    "thread-faults": _entry(
        "How many page faults the thread took during -w.",
        "Memory was touched for the first time, or was not locked.",
        ["capa status FILE -w 5", "ps -o min_flt,maj_flt -p PID"],
        ("Lock and touch the memory before the first frame (see memory-lock).", USER),
    ),
    "thread-migrations": _entry(
        "How often the thread changed cpus during -w.",
        "Its affinity changed, if the stage is pinned to one cpu.",
        ["taskset -pc TID"],
        ("Find what changes the affinity (see observed-cpus).", USER),
    ),
    "thread-preemptions": _entry(
        "How often something above the thread took its cpu during -w.",
        "A higher real-time thread on the same cpu. It counts the times and not their length.",
        [
            "capa check FILE   # foreign-rt-thread",
            "grep nr_involuntary /proc/PID/task/TID/sched",
        ],
        ("Move the higher thread to another cpu, or change the priorities in the file.", USER),
    ),
    "cpu-interrupts": _entry(
        "Which interrupts came to the stage's cpus during -w, besides the timer tick.",
        "The detail names each source and what moves it.",
        ["cat /proc/interrupts"],
        ("Move device interrupts (see irq-affinity).", ROOT),
    ),
    "cpu-softirqs": _entry(
        "Which deferred interrupt work ran on the stage's cpus during -w.",
        "It follows the interrupts, timers and wakeups there. The detail names what moves each.",
        ["cat /proc/softirqs"],
        ("Move the interrupts, or isolate the cpus at boot.", ROOT),
    ),
    "cgroup-throttle": _entry(
        "Whether the thread's cgroup held it up during -w.",
        "A cpu quota was used up, or memory passed memory.high.",
        ["cat /sys/fs/cgroup/<path from /proc/PID/cgroup>/cpu.stat"],
        ("Raise or remove the limit (see cgroup-cpu and cgroup-memory).", ROOT),
    ),
    # The other threads of a process that holds a stage.
    "observed-process": _entry(
        "The process that holds a stage could not be read.",
        "It ended while capa looked.",
        ["capa status FILE"],
        ("Look at the node's own output for why it ended.", USER),
    ),
    "record": _entry(
        "Whether capa knows which threads of the process hold a stage.",
        "The process keeps no record: it does not use capa, or could not write to /dev/shm. Other "
        "processes then see its stage as unbound.",
        ["ls -l /dev/shm/capa.*"],
        ("Check the space and permission of /dev/shm, or CAPA_RUN_DIR if it is set.", USER),
    ),
    "undeclared-rt-thread": _entry(
        "Which real-time threads of the process no stage explains.",
        "A library or the node raised them itself, or a stage's child kept its priority.",
        ["ps -Lo tid,cls,rtprio,psr,comm -p PID"],
        ("Declare the thread as a stage, or stop what raises it.", USER),
    ),
    "stage-cpu-shared": _entry(
        "Whether normal threads the stage started stayed on its cpus.",
        "The children inherited the cpus of a hard or nohz_full stage.",
        ["ps -Lo tid,cls,psr,pcpu,comm -p PID"],
        ("Declare children_cpus for the stage (capad moves them).", USER),
    ),
    "io-uring": _entry(
        "Whether io_uring helper threads run in the process.",
        "They take the cpus of the thread that made them, an isolated one included.",
        ["ps -Lo tid,cls,psr,comm -p PID | grep iou-"],
        ("Set IORING_SETUP_SQ_AFF, and register the workers' cpus.", USER),
    ),
}
