#!/usr/bin/env python3
"""Apply Rewind VM ARM64 guest kernel patches and hooks to a Linux 7.2 source tree.

Used both by `guest/linux/arm64/build-guest.sh` and `nix/kernel.nix` so local
and Nix builds produce the exact same patched kernel tree.
"""

import pathlib
import subprocess
import sys


def already_patched(path: pathlib.Path, marker: str) -> bool:
    return path.exists() and marker in path.read_text()


def extract_non_x86_patch(patch_path: pathlib.Path) -> str:
    lines = patch_path.read_text().splitlines(keepends=True)
    out = []
    keep = False
    i = 0
    while i < len(lines):
        line = lines[i]
        if line.startswith("diff ") or (
            line.startswith("--- ") and not (i > 0 and lines[i - 1].startswith("diff "))
        ):
            target = ""
            for j in range(i, min(i + 5, len(lines))):
                if lines[j].startswith("+++ b/"):
                    target = lines[j][6:].split("\t")[0].strip()
                    break
            keep = bool(target) and not target.startswith("arch/x86/")
        if keep:
            out.append(line)
        i += 1
    return "".join(out)


def insert_once(src: pathlib.Path, rel: str, needle: str, replacement: str, marker: str) -> None:
    p = src / rel
    text = p.read_text()
    if marker in text:
        return
    if needle not in text:
        raise RuntimeError(f"needle not found in {rel}: {needle!r}")
    p.write_text(text.replace(needle, replacement, 1))


def main() -> None:
    if len(sys.argv) != 3:
        raise SystemExit(f"usage: {sys.argv[0]} <repo-root> <linux-src>")
    repo = pathlib.Path(sys.argv[1])
    src = pathlib.Path(sys.argv[2])

    # Apply generic arch-independent patches directly if not yet applied.
    for patch_name, check_file, marker in [
        ("rewind-dirents.patch", "fs/readdir.c", "rewind_dirents"),
        ("rewind-trace.patch", "kernel/trace/trace.c", "CONFIG_REWIND_GUEST"),
    ]:
        if not already_patched(src / check_file, marker):
            subprocess.run(
                ["patch", "-p1", "-d", str(src), "-i", str(repo / "guest/linux" / patch_name)],
                check=True,
            )

    # Apply only the non-arch/x86 hunks from the shared kernel patches.
    for patch_name, check_file, marker in [
        ("rewind-guest.patch", "drivers/char/random.c", "rewind_rng_reseed"),
        ("rewind-switch.patch", "kernel/sched/core.c", "rewind_switch"),
        ("rewind-time.patch", "kernel/sched/core.c", "rewind_switch(current, prev)"),
        ("rewind-cpus.patch", "drivers/base/cpu.c", "rewind_user_cpus"),
    ]:
        if not already_patched(src / check_file, marker):
            filtered = extract_non_x86_patch(repo / "guest/linux" / patch_name)
            if filtered.strip():
                subprocess.run(
                    ["patch", "-p1", "-d", str(src)],
                    input=filtered,
                    text=True,
                    check=True,
                )

    # Copy ARM64 Rewind platform source & header without clobbering Linux's own hypervisor.h.
    (src / "arch/arm64/include/asm/rewind.h").write_text(
        (repo / "guest/linux/arm64/hypervisor.h").read_text()
    )
    hyp_h = src / "arch/arm64/include/asm/hypervisor.h"
    tarball = src.parent / f"{src.name}.tar.xz"
    if tarball.exists() and "__ASM_ARM64_HYPERVISOR_H" in hyp_h.read_text():
        orig = subprocess.check_output(
            ["tar", "-xOf", str(tarball), f"{src.name}/arch/arm64/include/asm/hypervisor.h"],
            text=True,
        )
        hyp_h.write_text(orig)
    hyp_text = hyp_h.read_text()
    if "#include <asm/rewind.h>" not in hyp_text:
        idx = hyp_text.rfind("#endif")
        if idx == -1:
            hyp_h.write_text(hyp_text + "\n#include <asm/rewind.h>\n")
        else:
            hyp_h.write_text(hyp_text[:idx] + "#include <asm/rewind.h>\n\n" + hyp_text[idx:])
    (src / "arch/arm64/kernel/rewind.c").write_text(
        (repo / "guest/linux/arm64/rewind.c").read_text()
    )

    # 1. arch/arm64/Kconfig
    insert_once(
        src,
        "arch/arm64/Kconfig",
        'source "arch/arm64/kvm/Kconfig"',
        '''config REWIND_GUEST
\tbool "Rewind VM guest support"
\tdepends on ARM64
\tselect TRACEPOINTS
\tselect EVENT_TRACING
\thelp
\t  Rewind VM deterministic ARM64 guest platform.

source "arch/arm64/kvm/Kconfig"''',
        "config REWIND_GUEST",
    )

    # 1b. arch/arm64/include/asm/fixmap.h — permanent fixmap slot for Rewind MMIO page.
    insert_once(
        src,
        "arch/arm64/include/asm/fixmap.h",
        "\tFIX_EARLYCON_MEM_BASE,\n",
        "\tFIX_EARLYCON_MEM_BASE,\n\tFIX_REWIND_IO,\n",
        "FIX_REWIND_IO",
    )

    # 2. arch/arm64/kernel/Makefile
    insert_once(
        src,
        "arch/arm64/kernel/Makefile",
        "obj-$(CONFIG_COMPAT)",
        "obj-$(CONFIG_REWIND_GUEST)\t\t+= rewind.o\n\nobj-$(CONFIG_COMPAT)",
        "CONFIG_REWIND_GUEST",
    )

    # 3. arch/arm64/include/asm/timex.h
    insert_once(
        src,
        "arch/arm64/include/asm/timex.h",
        "#define get_cycles()\tarch_timer_read_counter()",
        """#ifdef CONFIG_REWIND_GUEST
unsigned long rewind_get_entropy(void);
#define get_cycles()\t\trewind_get_entropy()
#define random_get_entropy()\trewind_get_entropy()
#else
#define get_cycles()\tarch_timer_read_counter()
#endif""",
        "CONFIG_REWIND_GUEST",
    )

    # 4. arch/arm64/kernel/setup.c
    insert_once(
        src,
        "arch/arm64/kernel/setup.c",
        "#include <asm/xen/hypervisor.h>",
        "#include <asm/xen/hypervisor.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    insert_once(
        src,
        "arch/arm64/kernel/setup.c",
        "\tif (acpi_disabled)\n\t\tunflatten_device_tree();",
        "\tif (acpi_disabled)\n\t\tunflatten_device_tree();\n\n#ifdef CONFIG_REWIND_GUEST\n\trewind_init_platform();\n#endif",
        "rewind_init_platform",
    )

    # 5. arch/arm64/kernel/irq.c
    insert_once(
        src,
        "arch/arm64/kernel/irq.c",
        "#include <asm/exception.h>",
        "#include <asm/exception.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    insert_once(
        src,
        "arch/arm64/kernel/irq.c",
        "\tirqchip_init();",
        "#ifdef CONFIG_REWIND_GUEST\n\trewind_irq_init();\n#endif\n\tirqchip_init();",
        "rewind_irq_init",
    )

    # 6. arch/arm64/kernel/time.c
    insert_once(
        src,
        "arch/arm64/kernel/time.c",
        "#include <asm/paravirt.h>",
        "#include <asm/paravirt.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    time_c = src / "arch/arm64/kernel/time.c"
    old_time_hook = "#ifdef CONFIG_REWIND_GUEST\n\tif (rewind_running) {\n\t\trewind_timer_init();\n\t\treturn;\n\t}\n#endif"
    new_time_hook = (
        "#ifdef CONFIG_REWIND_GUEST\n"
        "\tif (rewind_running) {\n"
        "\t\tif (rewind_has_gic) {\n"
        "\t\t\tof_clk_init(NULL);\n"
        "\t\t\ttimer_probe();\n"
        "\t\t}\n"
        "\t\trewind_timer_init();\n"
        "\t\treturn;\n"
        "\t}\n"
        "#endif"
    )
    if old_time_hook in time_c.read_text():
        time_c.write_text(time_c.read_text().replace(old_time_hook, new_time_hook, 1))
    else:
        insert_once(
            src,
            "arch/arm64/kernel/time.c",
            "\tof_clk_init(NULL);",
            f"{new_time_hook}\n\tof_clk_init(NULL);",
            "rewind_has_gic",
        )

    # 7. arch/arm64/kernel/idle.c
    insert_once(
        src,
        "arch/arm64/kernel/idle.c",
        "#include <asm/sysreg.h>",
        "#include <asm/sysreg.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    insert_once(
        src,
        "arch/arm64/kernel/idle.c",
        "void __cpuidle arch_cpu_idle(void)\n{",
        "void __cpuidle arch_cpu_idle(void)\n{\n#ifdef CONFIG_REWIND_GUEST\n\tif (rewind_running) {\n\t\trewind_idle();\n\t\treturn;\n\t}\n#endif",
        "rewind_idle",
    )

    # 8. arch/arm64/kernel/traps.c
    insert_once(
        src,
        "arch/arm64/kernel/traps.c",
        "#include <asm/system_misc.h>",
        "#include <asm/system_misc.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    insert_once(
        src,
        "arch/arm64/kernel/traps.c",
        "\t\tpt_regs_write_reg(regs, rt, arch_timer_read_counter());",
        """#ifdef CONFIG_REWIND_GUEST
\t\tif (rewind_running)
\t\t\tpt_regs_write_reg(regs, rt, rewind_clock_now());
\t\telse
#endif
\t\tpt_regs_write_reg(regs, rt, arch_timer_read_counter());""",
        "rewind_clock_now",
    )
    insert_once(
        src,
        "arch/arm64/kernel/traps.c",
        "\t\tpt_regs_write_reg(regs, rt, arch_timer_get_rate());",
        """#ifdef CONFIG_REWIND_GUEST
\t\tif (rewind_running)
\t\t\tpt_regs_write_reg(regs, rt, NSEC_PER_SEC);
\t\telse
#endif
\t\tpt_regs_write_reg(regs, rt, arch_timer_get_rate());""",
        "NSEC_PER_SEC",
    )

    # 9. arch/arm64/kernel/process.c
    insert_once(
        src,
        "arch/arm64/kernel/process.c",
        "#include <asm/system_misc.h>",
        "#include <asm/system_misc.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    insert_once(
        src,
        "arch/arm64/kernel/process.c",
        "void machine_halt(void)\n{\n\tlocal_irq_disable();\n\tsmp_send_stop();\n\twhile (1);\n}",
        """void machine_halt(void)
{
\tlocal_irq_disable();
\tsmp_send_stop();
#ifdef CONFIG_REWIND_GUEST
\tif (rewind_running)
\t\trewind_halt();
#endif
\twhile (1);
}""",
        "rewind_halt",
    )
    insert_once(
        src,
        "arch/arm64/kernel/process.c",
        "void machine_power_off(void)\n{\n\tlocal_irq_disable();\n\tsmp_send_stop();\n\tdo_kernel_power_off();\n}",
        """void machine_power_off(void)
{
\tlocal_irq_disable();
\tsmp_send_stop();
#ifdef CONFIG_REWIND_GUEST
\tif (rewind_running)
\t\trewind_power_off();
#endif
\tdo_kernel_power_off();
}""",
        "rewind_power_off",
    )
    insert_once(
        src,
        "arch/arm64/kernel/process.c",
        "void machine_restart(char *cmd)\n{",
        """void machine_restart(char *cmd)
{
#ifdef CONFIG_REWIND_GUEST
\tif (rewind_running)
\t\trewind_restart();
#endif""",
        "rewind_restart",
    )

    # 10. arch/arm64/kernel/cpuinfo.c
    insert_once(
        src,
        "arch/arm64/kernel/cpuinfo.c",
        "#include <asm/cpu.h>",
        "#include <asm/cpu.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    insert_once(
        src,
        "arch/arm64/kernel/cpuinfo.c",
        "static void *c_start(struct seq_file *m, loff_t *pos)\n{\n\t*pos = cpumask_next(*pos - 1, cpu_online_mask);",
        """static void *c_start(struct seq_file *m, loff_t *pos)
{
#ifdef CONFIG_REWIND_GUEST
\tif (rewind_user_cpus() > 1)
\t\treturn *pos < rewind_user_cpus() ? &per_cpu(cpu_data, 0) : NULL;
#endif
\t*pos = cpumask_next(*pos - 1, cpu_online_mask);""",
        "rewind_user_cpus",
    )

    # 11. arch/arm64/include/asm/irq_work.h & arch/arm64/kernel/smp.c:
    # Rewind has 1 vCPU and no GIC/IPI controller, so irq_work runs via timer ticks
    # (just like x86_64 CONFIG_SMP=n) instead of calling smp_cross_call().
    insert_once(
        src,
        "arch/arm64/include/asm/irq_work.h",
        "static inline bool arch_irq_work_has_interrupt(void)\n{\n\treturn true;\n}",
        """static inline bool arch_irq_work_has_interrupt(void)
{
#ifdef CONFIG_REWIND_GUEST
\textern bool rewind_running;
\tif (rewind_running)
\t\treturn false;
#endif
\treturn true;
}""",
        "CONFIG_REWIND_GUEST",
    )
    insert_once(
        src,
        "arch/arm64/kernel/smp.c",
        "void arch_irq_work_raise(void)\n{\n\tsmp_cross_call(cpumask_of(smp_processor_id()), IPI_IRQ_WORK);\n}",
        """void arch_irq_work_raise(void)
{
#ifdef CONFIG_REWIND_GUEST
\textern bool rewind_running;
\tif (rewind_running)
\t\treturn;
#endif
\tsmp_cross_call(cpumask_of(smp_processor_id()), IPI_IRQ_WORK);
}""",
        "CONFIG_REWIND_GUEST",
    )

    # 12. Deterministic ARM64 KVM L1 timer & counter virtualization:
    # Drive L2 physical counter (`CNTPCT_EL0`) and software-emulated L2 timers
    # strictly from Rewind's deterministic virtual clock (`rewind_clock_now`),
    # and never arm L1's host hardware vtimer when running under Rewind.
    insert_once(
        src,
        "arch/arm64/kvm/arch_timer.c",
        "#include <asm/kvm_hyp.h>",
        "#include <asm/kvm_hyp.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    insert_once(
        src,
        "arch/arm64/kvm/arch_timer.c",
        "u64 kvm_phys_timer_read(void)\n{\n\treturn timecounter->cc->read(timecounter->cc);\n}",
        """u64 kvm_phys_timer_read(void)
{
#ifdef CONFIG_REWIND_GUEST
\tif (rewind_running)
\t\treturn rewind_kvm_counter_read();
#endif
\treturn timecounter->cc->read(timecounter->cc);
}""",
        "rewind_kvm_counter_read",
    )
    insert_once(
        src,
        "arch/arm64/kvm/arch_timer.c",
        "\t\twrite_sysreg_el0(timer_get_ctl(ctx), SYS_CNTV_CTL);",
        """#ifdef CONFIG_REWIND_GUEST
\t\t/* rewind: never arm host hardware vtimer */
\t\tif (rewind_running)
\t\t\twrite_sysreg_el0(0, SYS_CNTV_CTL);
\t\telse
#endif
\t\twrite_sysreg_el0(timer_get_ctl(ctx), SYS_CNTV_CTL);""",
        "rewind: never arm host hardware vtimer",
    )
    insert_once(
        src,
        "arch/arm64/kvm/arch_timer.c",
        "\t\twrite_sysreg_el0(timer_get_ctl(ctx), SYS_CNTP_CTL);",
        """#ifdef CONFIG_REWIND_GUEST
\t\t/* rewind: never arm host hardware ptimer */
\t\tif (rewind_running)
\t\t\twrite_sysreg_el0(0, SYS_CNTP_CTL);
\t\telse
#endif
\t\twrite_sysreg_el0(timer_get_ctl(ctx), SYS_CNTP_CTL);""",
        "rewind: never arm host hardware ptimer",
    )
    insert_once(
        src,
        "arch/arm64/kvm/arch_timer.c",
        "void kvm_timer_cpu_up(void)\n{\n\tenable_percpu_irq(host_vtimer_irq, host_vtimer_irq_flags);",
        """void kvm_timer_cpu_up(void)
{
#ifdef CONFIG_REWIND_GUEST
\tif (rewind_running)
\t\treturn;
#endif
\tenable_percpu_irq(host_vtimer_irq, host_vtimer_irq_flags);""",
        "kvm_timer_cpu_up(void)\n{\n#ifdef CONFIG_REWIND_GUEST",
    )
    insert_once(
        src,
        "drivers/clocksource/arm_arch_timer.c",
        "#include <asm/arch_timer.h>",
        "#include <asm/arch_timer.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    insert_once(
        src,
        "drivers/clocksource/arm_arch_timer.c",
        "\tarch_timer_read_counter = rd;",
        """#ifdef CONFIG_REWIND_GUEST
\tif (rewind_running) {
\t\trd = rewind_kvm_counter_read;
\t\tscr = rewind_kvm_counter_read;
\t}
#endif
\tarch_timer_read_counter = rd;""",
        "rewind_kvm_counter_read",
    )
    insert_once(
        src,
        "drivers/clocksource/arm_arch_timer.c",
        "\tflags = check_ppi_trigger(arch_timer_ppi[arch_timer_uses_ppi]);\n\tenable_percpu_irq(arch_timer_ppi[arch_timer_uses_ppi], flags);",
        """#ifdef CONFIG_REWIND_GUEST
\t/* arch_timer_starting_cpu_rewind_skip */
\tif (rewind_running)
\t\treturn 0;
#endif
\tflags = check_ppi_trigger(arch_timer_ppi[arch_timer_uses_ppi]);
\tenable_percpu_irq(arch_timer_ppi[arch_timer_uses_ppi], flags);""",
        "arch_timer_starting_cpu_rewind_skip",
    )
    insert_once(
        src,
        "arch/arm64/lib/delay.c",
        "#include <clocksource/arm_arch_timer.h>",
        "#include <clocksource/arm_arch_timer.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    insert_once(
        src,
        "arch/arm64/lib/delay.c",
        "void __delay(unsigned long cycles)\n{",
        """void __delay(unsigned long cycles)
{
#ifdef CONFIG_REWIND_GUEST
\tif (rewind_running) {
\t\twhile (cycles--)
\t\t\tbarrier();
\t\treturn;
\t}
#endif""",
        "CONFIG_REWIND_GUEST",
    )
    # 13. Synchronize pending GICv3 SPIs deterministically around KVM_RUN IRQ
    # mask/unmask boundaries so asynchronous GIC delivery cannot slip by one L2 exit.
    insert_once(
        src,
        "arch/arm64/kvm/arm.c",
        "#include <asm/kvm_emulate.h>",
        "#include <asm/kvm_emulate.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    insert_once(
        src,
        "arch/arm64/kvm/arm.c",
        "\t\tlocal_irq_disable();\n\n\t\tkvm_vgic_flush_hwstate(vcpu);",
        """#ifdef CONFIG_REWIND_GUEST
\t\trewind_sync_irq();
#endif
\t\tlocal_irq_disable();

\t\tkvm_vgic_flush_hwstate(vcpu);""",
        "rewind_sync_irq();\n#endif\n\t\tlocal_irq_disable();",
    )
    insert_once(
        src,
        "arch/arm64/kvm/arm.c",
        "\t\tguest_timing_exit_irqoff();\n\n\t\tlocal_irq_enable();",
        """\t\tguest_timing_exit_irqoff();

\t\tlocal_irq_enable();
#ifdef CONFIG_REWIND_GUEST
\t\trewind_sync_irq();
#endif""",
        "local_irq_enable();\n#ifdef CONFIG_REWIND_GUEST\n\t\trewind_sync_irq();",
    )
    # 14. Fast-path EL2 emulation of rewritten L2 `msr daif` / `msr daifclr`
    # (`hvc #0x5200..0x522f`): updates L2 SPSR_EL2.DAIF in EL2 and immediately
    # ERETs back to L2 (context-synchronizing!), pinning virtual IRQ delivery
    # to the exact instruction after IRQ unmasking with zero pipeline jitter.
    insert_once(
        src,
        "arch/arm64/kvm/hyp/include/hyp/switch.h",
        "\t/* Check if there's an exit handler and allow it to handle the exit. */\n\tif (kvm_hyp_handle_exit(vcpu, exit_code, handlers))",
        """#ifdef CONFIG_REWIND_GUEST
\tif (kvm_vcpu_trap_get_class(vcpu) == ESR_ELx_EC_HVC64) {
\t\tu32 imm = kvm_vcpu_get_esr(vcpu) & 0xffff;
\t\tif ((imm & 0xffe0) == 0x5200) {
\t\t\tu32 rt = imm & 0x1f;
\t\t\tu64 val = (rt < 31) ? vcpu_get_reg(vcpu, rt) : 0;
\t\t\tu64 spsr = read_sysreg_el2(SYS_SPSR);
\t\t\tspsr = (spsr & ~0x3c0ULL) | (val & 0x3c0ULL);
\t\t\twrite_sysreg_el2(spsr, SYS_SPSR);
\t\t\tgoto guest;
\t\t} else if ((imm & 0xfff0) == 0x5220) {
\t\t\tu64 clr = (u64)(imm & 0xf) << 6;
\t\t\twrite_sysreg_el2(read_sysreg_el2(SYS_SPSR) & ~clr, SYS_SPSR);
\t\t\tgoto guest;
\t\t}
\t}
#endif
\t/* Check if there's an exit handler and allow it to handle the exit. */
\tif (kvm_hyp_handle_exit(vcpu, exit_code, handlers))""",
        "(imm & 0xffe0) == 0x5200",
    )
    insert_once(
        src,
        "arch/arm64/kvm/hyp/nvhe/timer-sr.c",
        "\tif (is_protected_kvm_enabled() ||\n\t    !kern_hyp_va(vcpu->kvm)->arch.timer_data.poffset)\n\t\tset |= CNTHCTL_EL1PCTEN;\n\telse\n\t\tclr |= CNTHCTL_EL1PCTEN;",
        """#ifdef CONFIG_REWIND_GUEST
\tclr |= CNTHCTL_EL1PCTEN;
#else
\tif (is_protected_kvm_enabled() ||
\t    !kern_hyp_va(vcpu->kvm)->arch.timer_data.poffset)
\t\tset |= CNTHCTL_EL1PCTEN;
\telse
\t\tclr |= CNTHCTL_EL1PCTEN;
#endif""",
        "CONFIG_REWIND_GUEST",
    )
    insert_once(
        src,
        "arch/arm64/kvm/hyp/include/hyp/switch.h",
        "\tcase SYS_CNTPCT_EL0:\n\tcase SYS_CNTPCTSS_EL0:\n\t\tif (vcpu_has_nv(vcpu)) {",
        """\tcase SYS_CNTPCT_EL0:
\tcase SYS_CNTPCTSS_EL0:
#ifdef CONFIG_REWIND_GUEST
\t\treturn false;
#endif
\t\tif (vcpu_has_nv(vcpu)) {""",
        "CONFIG_REWIND_GUEST",
    )

    print("All ARM64 Rewind kernel patches applied cleanly.")


if __name__ == "__main__":
    main()
