/*
 * Minimal x86_64 L2 KVM determinism probe run inside an L1 Rewind VM with
 * `nested_kvm=true`. Exercises:
 *   1. KVM_GET_SUPPORTED_CPUID determinism (TSC + TSC_DEADLINE advertised;
 *      RDRAND, RDSEED, VMX, SVM, and PMU hidden).
 *   2. KVM_CREATE_IRQCHIP + KVM_CREATE_PIT2 + 64-bit long mode L2 guest.
 *   3. Trapped L2 RDTSC across I/O exits (monotonic & deterministic 1 GHz).
 *   4. L2 LAPIC one-shot timer (50 ms) + HLT -> L1 hrtimer -> L0 virtual time
 *      fast-forward -> vector 0x30 IRQ delivery into L2 IDT.
 *   5. KVM_GET_CLOCK monotonic deterministic delta.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/kvm.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>

#define L2_RAM_SIZE (2U << 20)
#define GPA_PML4    0x001000ULL
#define GPA_PDPT    0x002000ULL
#define GPA_PD_LOW  0x003000ULL
#define GPA_PDPT_HI 0x004000ULL
#define GPA_PD_APIC 0x005000ULL
#define GPA_GDT     0x006000ULL
#define GPA_IDT     0x007000ULL
#define GPA_STACK   0x00f000ULL
#define GPA_CODE    0x010000ULL
#define GPA_ISR     0x011000ULL
#define GPA_DATA    0x020000ULL

#define PORT_MARK   0xe9
#define PORT_EXIT   0xf4

static void die(const char *msg) {
    fprintf(stderr, "l2_x86_probe FAIL: %s (errno=%d: %s)\n", msg, errno, strerror(errno));
    exit(1);
}

static void write_idt_gate(uint8_t *ram, unsigned vec, uint64_t handler) {
    uint8_t *e = ram + GPA_IDT + (size_t)vec * 16;
    uint16_t off_lo = (uint16_t)(handler & 0xffffU);
    uint16_t sel = 0x08;
    uint8_t ist = 0;
    uint8_t type_attr = 0x8e; /* Present, DPL=0, 64-bit interrupt gate */
    uint16_t off_mid = (uint16_t)((handler >> 16) & 0xffffU);
    uint32_t off_hi = (uint32_t)(handler >> 32);
    uint32_t zero = 0;

    memcpy(e + 0, &off_lo, 2);
    memcpy(e + 2, &sel, 2);
    e[4] = ist;
    e[5] = type_attr;
    memcpy(e + 6, &off_mid, 2);
    memcpy(e + 8, &off_hi, 4);
    memcpy(e + 12, &zero, 4);
}

static void setup_l2_tables(uint8_t *ram) {
    uint64_t *pml4 = (uint64_t *)(ram + GPA_PML4);
    uint64_t *pdpt = (uint64_t *)(ram + GPA_PDPT);
    uint64_t *pd_low = (uint64_t *)(ram + GPA_PD_LOW);
    uint64_t *pd_apic = (uint64_t *)(ram + GPA_PD_APIC);
    uint64_t *gdt = (uint64_t *)(ram + GPA_GDT);

    /* Identity map 0..2 MiB (2 MiB huge page) and 0xfee00000..0xfef00000 (LAPIC MMIO). */
    pml4[0] = GPA_PDPT | 0x03ULL;
    pdpt[0] = GPA_PD_LOW | 0x03ULL;
    pd_low[0] = 0x00000000ULL | 0x83ULL; /* P | RW | PS */

    /* 0xfee00000 is in PDPT[3] (3 GiB..4 GiB), PD entry (0x3ee00000 >> 21) = 503. */
    pdpt[3] = GPA_PD_APIC | 0x03ULL;
    pd_apic[503] = 0xfee00000ULL | 0x9bULL; /* P | RW | PWT | PCD | PS */

    /* Minimal 64-bit GDT: null, 64-bit code (0x08), data (0x10). */
    gdt[0] = 0;
    gdt[1] = 0x00af9a000000ffffULL;
    gdt[2] = 0x00cf92000000ffffULL;

    write_idt_gate(ram, 0x30, GPA_ISR);
}

static void emit_l2_code(uint8_t *ram) {
    /*
     * Main L2 payload at GPA_CODE (0x10000):
     *   rdtsc
     *   shl rdx, 32; or rax, rdx
     *   mov [0x20000], rax          ; t0
     *   mov al, 0x41; out 0xe9, al  ; IO exit marker
     *   rdtsc
     *   shl rdx, 32; or rax, rdx
     *   mov [0x20008], rax          ; t1
     *   mov edi, 0xfee00000         ; LAPIC base
     *   mov dword [rdi+0x0f0], 0x1ff       ; SVR enable + spurious 0xff
     *   mov dword [rdi+0x3e0], 0x0b        ; divide config = 1
     *   mov dword [rdi+0x320], 0x30        ; LVT timer = one-shot vector 0x30
     *   mov dword [rdi+0x380], 50000000    ; initial count = 50 ms at 1 GHz
     *   sti
     *   hlt
     *   cli
     *   rdtsc
     *   shl rdx, 32; or rax, rdx
     *   mov [0x20010], rax          ; t2
     *   xor eax, eax; out 0xf4, al  ; clean exit
     *   hlt
     */
    static const uint8_t main_code[] = {
        /* rdtsc; shl rdx, 32; or rax, rdx */
        0x0f, 0x31,
        0x48, 0xc1, 0xe2, 0x20,
        0x48, 0x09, 0xd0,
        /* mov rbx, 0x20000; mov [rbx], rax */
        0x48, 0xc7, 0xc3, 0x00, 0x00, 0x02, 0x00,
        0x48, 0x89, 0x03,
        /* mov al, 0x41; out 0xe9, al */
        0xb0, 0x41,
        0xe6, PORT_MARK,
        /* rdtsc; shl rdx, 32; or rax, rdx; mov [rbx+8], rax */
        0x0f, 0x31,
        0x48, 0xc1, 0xe2, 0x20,
        0x48, 0x09, 0xd0,
        0x48, 0x89, 0x43, 0x08,
        /* mov ecx, 0x10 (MSR_IA32_TSC); rdmsr; shl rdx, 32; or rax, rdx; mov [rbx+0x28], rax */
        0xb9, 0x10, 0x00, 0x00, 0x00,
        0x0f, 0x32,
        0x48, 0xc1, 0xe2, 0x20,
        0x48, 0x09, 0xd0,
        0x48, 0x89, 0x43, 0x28,
        /* mov edi, 0xfee00000 */
        0xbf, 0x00, 0x00, 0xe0, 0xfe,
        /* mov dword [rdi+0x0f0], 0x1ff */
        0xc7, 0x87, 0xf0, 0x00, 0x00, 0x00, 0xff, 0x01, 0x00, 0x00,
        /* mov dword [rdi+0x3e0], 0x0b */
        0xc7, 0x87, 0xe0, 0x03, 0x00, 0x00, 0x0b, 0x00, 0x00, 0x00,
        /* mov dword [rdi+0x320], 0x30 */
        0xc7, 0x87, 0x20, 0x03, 0x00, 0x00, 0x30, 0x00, 0x00, 0x00,
        /* mov dword [rdi+0x380], 50000000 (0x02faf080) */
        0xc7, 0x87, 0x80, 0x03, 0x00, 0x00, 0x80, 0xf0, 0xfa, 0x02,
        /* sti; hlt; cli */
        0xfb,
        0xf4,
        0xfa,
        /* rdtsc; shl rdx, 32; or rax, rdx; mov [rbx+16], rax */
        0x0f, 0x31,
        0x48, 0xc1, 0xe2, 0x20,
        0x48, 0x09, 0xd0,
        0x48, 0x89, 0x43, 0x10,
        /* xor eax, eax; out 0xf4, al; hlt */
        0x31, 0xc0,
        0xe6, PORT_EXIT,
        0xf4,
    };

    /*
     * Vector 0x30 ISR at GPA_ISR (0x11000):
     *   push rax; push rdi
     *   mov edi, 0x20020
     *   inc qword [rdi]
     *   mov edi, 0xfee000b0
     *   mov dword [rdi], 0          ; LAPIC EOI
     *   pop rdi; pop rax
     *   iretq
     */
    static const uint8_t isr_code[] = {
        0x50,
        0x57,
        0xbf, 0x20, 0x00, 0x02, 0x00,
        0x48, 0xff, 0x07,
        0xbf, 0xb0, 0x00, 0xe0, 0xfe,
        0xc7, 0x07, 0x00, 0x00, 0x00, 0x00,
        0x5f,
        0x58,
        0x48, 0xcf,
    };

    memcpy(ram + GPA_CODE, main_code, sizeof(main_code));
    memcpy(ram + GPA_ISR, isr_code, sizeof(isr_code));
}

int main(void) {
    int kvm = open("/dev/kvm", O_RDWR | O_CLOEXEC);
    if (kvm < 0)
        die("open /dev/kvm");

    int api = ioctl(kvm, KVM_GET_API_VERSION, 0);
    if (api != 12)
        die("KVM_GET_API_VERSION != 12");

    /* Check supported CPUID determinism guarantees from L1 KVM. */
    struct {
        struct kvm_cpuid2 hdr;
        struct kvm_cpuid_entry2 entries[256];
    } cpuid;
    memset(&cpuid, 0, sizeof(cpuid));
    cpuid.hdr.nent = 256;
    if (ioctl(kvm, KVM_GET_SUPPORTED_CPUID, &cpuid.hdr) < 0)
        die("KVM_GET_SUPPORTED_CPUID");

    bool has_tsc = false;
    bool has_tsc_deadline = false;
    for (uint32_t i = 0; i < cpuid.hdr.nent; i++) {
        struct kvm_cpuid_entry2 *e = &cpuid.entries[i];
        if (e->function == 1 && e->index == 0) {
            has_tsc = (e->edx & (1U << 4)) != 0;
            has_tsc_deadline = (e->ecx & (1U << 24)) != 0;
            if (e->ecx & (1U << 30))
                die("L1 KVM advertised RDRAND in supported CPUID");
            if (e->ecx & (1U << 5))
                die("L1 KVM advertised VMX in supported CPUID");
        } else if (e->function == 7 && e->index == 0) {
            if (e->ebx & (1U << 18))
                die("L1 KVM advertised RDSEED in supported CPUID");
        } else if (e->function == 0x80000001U && e->index == 0) {
            if (e->ecx & (1U << 2))
                die("L1 KVM advertised SVM in supported CPUID");
        }
    }
    if (!has_tsc || !has_tsc_deadline)
        die("L1 KVM did not advertise emulated TSC + TSC_DEADLINE_TIMER");
    printf("L2_CPUID_OK\n");
    fflush(stdout);

    int vm = ioctl(kvm, KVM_CREATE_VM, 0);
    if (vm < 0)
        die("KVM_CREATE_VM");

    if (ioctl(vm, KVM_SET_TSS_ADDR, 0xfffbd000UL) < 0)
        die("KVM_SET_TSS_ADDR");
    if (ioctl(vm, KVM_CREATE_IRQCHIP, 0) < 0)
        die("KVM_CREATE_IRQCHIP");
    struct kvm_pit_config pit = { .flags = KVM_PIT_SPEAKER_DUMMY };
    if (ioctl(vm, KVM_CREATE_PIT2, &pit) < 0)
        die("KVM_CREATE_PIT2");

    uint8_t *ram = mmap(NULL, L2_RAM_SIZE, PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (ram == MAP_FAILED)
        die("mmap L2 RAM");
    memset(ram, 0, L2_RAM_SIZE);

    struct kvm_userspace_memory_region region = {
        .slot = 0,
        .flags = 0,
        .guest_phys_addr = 0,
        .memory_size = L2_RAM_SIZE,
        .userspace_addr = (uint64_t)(uintptr_t)ram,
    };
    if (ioctl(vm, KVM_SET_USER_MEMORY_REGION, &region) < 0)
        die("KVM_SET_USER_MEMORY_REGION");

    int vcpu = ioctl(vm, KVM_CREATE_VCPU, 0);
    if (vcpu < 0)
        die("KVM_CREATE_VCPU");

    if (ioctl(vcpu, KVM_SET_CPUID2, &cpuid.hdr) < 0)
        die("KVM_SET_CPUID2");

    setup_l2_tables(ram);
    emit_l2_code(ram);

    struct kvm_sregs sregs;
    if (ioctl(vcpu, KVM_GET_SREGS, &sregs) < 0)
        die("KVM_GET_SREGS");
    sregs.cr3 = GPA_PML4;
    sregs.cr4 = (1ULL << 5); /* PAE */
    sregs.cr0 = (1ULL << 0) | (1ULL << 31); /* PE | PG */
    sregs.efer = (1ULL << 8) | (1ULL << 10); /* LME | LMA */
    sregs.gdt.base = GPA_GDT;
    sregs.gdt.limit = 23;
    sregs.idt.base = GPA_IDT;
    sregs.idt.limit = 0xfff;
    memset(&sregs.cs, 0, sizeof(sregs.cs));
    sregs.cs.selector = 0x08;
    sregs.cs.type = 11;
    sregs.cs.present = 1;
    sregs.cs.s = 1;
    sregs.cs.l = 1;
    sregs.cs.g = 1;
    sregs.cs.limit = 0xffffffffU;
    struct kvm_segment data_seg = {
        .base = 0,
        .limit = 0xffffffffU,
        .selector = 0x10,
        .type = 3,
        .present = 1,
        .s = 1,
        .db = 1,
        .g = 1,
    };
    sregs.ds = data_seg;
    sregs.es = data_seg;
    sregs.fs = data_seg;
    sregs.gs = data_seg;
    sregs.ss = data_seg;
    if (ioctl(vcpu, KVM_SET_SREGS, &sregs) < 0)
        die("KVM_SET_SREGS");

    struct kvm_regs regs;
    memset(&regs, 0, sizeof(regs));
    regs.rflags = 0x2;
    regs.rip = GPA_CODE;
    regs.rsp = GPA_STACK;
    if (ioctl(vcpu, KVM_SET_REGS, &regs) < 0)
        die("KVM_SET_REGS");

    int run_size = ioctl(kvm, KVM_GET_VCPU_MMAP_SIZE, 0);
    if (run_size < 0)
        die("KVM_GET_VCPU_MMAP_SIZE");
    struct kvm_run *run = mmap(NULL, (size_t)run_size, PROT_READ | PROT_WRITE,
                               MAP_SHARED, vcpu, 0);
    if (run == MAP_FAILED)
        die("mmap kvm_run");

    struct kvm_clock_data clk0 = {0}, clk1 = {0};
    if (ioctl(vm, KVM_GET_CLOCK, &clk0) < 0)
        die("KVM_GET_CLOCK before");

    int mark_seen = 0;
    bool done = false;
    for (int iter = 0; iter < 128 && !done; iter++) {
        int r = ioctl(vcpu, KVM_RUN, 0);
        if (r < 0) {
            if (errno == EINTR)
                continue;
            die("KVM_RUN");
        }
        switch (run->exit_reason) {
        case KVM_EXIT_IO: {
            uint8_t val = *((uint8_t *)run + run->io.data_offset);
            if (run->io.port == PORT_MARK && run->io.direction == KVM_EXIT_IO_OUT) {
                mark_seen++;
                printf("L2_IO_MARK=0x%02x\n", val);
                fflush(stdout);
            } else if (run->io.port == PORT_EXIT && run->io.direction == KVM_EXIT_IO_OUT) {
                done = true;
            } else {
                fprintf(stderr, "unexpected IO port=0x%x dir=%u\n",
                        run->io.port, run->io.direction);
                return 1;
            }
            break;
        }
        case KVM_EXIT_HLT:
            done = true;
            break;
        case KVM_EXIT_INTR:
            break;
        default:
            fprintf(stderr, "unexpected KVM_EXIT reason=%u\n", run->exit_reason);
            return 1;
        }
    }
    if (!done || mark_seen != 1)
        die("L2 guest did not complete cleanly");

    if (ioctl(vm, KVM_GET_CLOCK, &clk1) < 0)
        die("KVM_GET_CLOCK after");

    uint64_t t0 = 0, t1 = 0, t2 = 0, irqs = 0, msr_tsc = 0;
    memcpy(&t0, ram + GPA_DATA + 0, 8);
    memcpy(&t1, ram + GPA_DATA + 8, 8);
    memcpy(&t2, ram + GPA_DATA + 16, 8);
    memcpy(&irqs, ram + GPA_DATA + 32, 8);
    memcpy(&msr_tsc, ram + GPA_DATA + 40, 8);

    uint64_t dt_io = t1 - t0;
    uint64_t dt_timer = t2 - t1;
    uint64_t dt_clk = clk1.clock - clk0.clock;

    printf("L2_TSC_T0=%llu\n", (unsigned long long)t0);
    printf("L2_TSC_T1=%llu\n", (unsigned long long)t1);
    printf("L2_MSR_TSC=%llu\n", (unsigned long long)msr_tsc);
    printf("L2_TSC_T2=%llu\n", (unsigned long long)t2);
    printf("L2_TSC_DT_IO=%llu\n", (unsigned long long)dt_io);
    printf("L2_TSC_DT_TIMER=%llu\n", (unsigned long long)dt_timer);
    printf("L2_KVMCLOCK_DT=%llu\n", (unsigned long long)dt_clk);
    printf("L2_IRQ_COUNT=%llu\n", (unsigned long long)irqs);

    if (t1 <= t0)
        die("L2 RDTSC did not advance across IO exit");
    if (msr_tsc < t1 || msr_tsc > t2)
        die("L2 RDMSR(MSR_IA32_TSC) not consistent with emulated TSC");
    if (irqs != 1)
        die("L2 LAPIC timer interrupt count != 1");
    if (dt_timer < 45000000ULL)
        die("L2 RDTSC did not advance by ~50 ms across LAPIC timer HLT");
    if (dt_clk < 45000000ULL)
        die("KVM_GET_CLOCK did not advance by ~50 ms");

    printf("L2_X86_PROBE_OK\n");
    fflush(stdout);
    return 0;
}
