/* Owner additive raw-SMP ABI proof — GUEST-side key derivation.
 *
 * The pinned S132 SoftDevice face cannot carry SMP PDUs (its Security
 * Manager owns the state machine; every security SVC exchanges semantic
 * values, never a PDU byte array). This firmware uses the OWNER-only SVCs
 * 0xC0..0xC3 — a deliberately additive ABI outside the pinned 0x60..0xBF
 * range — to take the real Bumble Pairing PublicKey/Random PDUs captured
 * on the air bridge, derive DHKey + LTK with the engine's LE Secure
 * Connections crypto, store the LTK for host readback, and post its own
 * raw DHKey-Check PDU back to the air side.
 *
 * Guest scalar = Bumble's SMP debug-mode private key (Core Spec Vol 3 H,
 * bumble/smp.py SMP_DEBUG_KEY_PRIVATE), which the bridge enables on its
 * central. The peer's public point arrives in the captured 0x0C PDU, so
 * the guest computes the SAME DHKey/LTK as the air-side stack and the
 * host can prove both sides agree numerically.
 *
 * Built with the owner xpack GCC 14.2.1 flags + blinky/link_c_nrf.ld:
 *   ${TC}gcc -mcpu=cortex-m4 -mthumb -mfpu=fpv4-sp-d16 -mfloat-abi=hard \
 *     -Os -ffreestanding -nostdlib -T blinky/link_c_nrf.ld ble_smp_guest.c \
 *     -o ble_smp_guest.elf && ${TC}objcopy -O binary ... ble_smp_guest.bin
 */
typedef unsigned int u32;
typedef unsigned short u16;
typedef unsigned char u8;
#define REG32(a) (*(volatile u32 *)(a))
#define UARTE_ENABLE 0x40002500u
#define UARTE_TXD    0x4000251Cu

#define SVC_OWNER_SMP_PDU_TAKE  0xC0u
#define SVC_OWNER_SMP_PDU_POST  0xC1u
#define SVC_OWNER_SMP_DERIVE    0xC2u
#define SVC_OWNER_SMP_STORE_LTK 0xC3u

static void uart_putc(char c) { REG32(UARTE_TXD) = (u32)(u8)c; }
static void uart_print(const char *s) { while (*s) uart_putc(*s++); }
static void uart_hex(u8 v) {
    const char *h = "0123456789ABCDEF";
    uart_putc(h[v >> 4]); uart_putc(h[v & 15]);
}
static u32 svc0(u32 num) {
    register u32 a __asm__("r0") = 0;
    __asm__ volatile("svc %[n]" : "+r"(a) : [n] "i"(num) : "memory");
    return a;
}
static u32 svc2(u32 num, u32 r0, u32 r1) {
    register u32 a __asm__("r0") = r0;
    register u32 b __asm__("r1") = r1;
    __asm__ volatile("svc %[n]" : "+r"(a) : "r"(b), [n] "i"(num) : "memory");
    return a;
}

/* Bumble SMP debug-mode private key, BIG-endian (math order). */
static const u8 PRIV_BE[32] = {
    0x3f,0x49,0xf6,0xd4,0xa3,0xc5,0x5f,0x38,0x74,0xc9,0xb3,0xe3,0xd2,0x10,0x3f,0x50,
    0x4a,0xff,0x60,0x7b,0xeb,0x40,0xb7,0x99,0x58,0x99,0xb8,0xa6,0xcd,0x3c,0x1a,0xbd,
};

/* RAM buffers: the owner emulator zeroes RAM and this image has no C
 * runtime .data copy loop, so every field we read is written first. */
static u8 pdu[80]       __attribute__((section(".data")));
static u8 req[242]      __attribute__((section(".data")));
static u8 out_pdu[33]   __attribute__((section(".data")));

/* Take one raw SMP PDU from the host queue; returns length (0 = empty). */
static u32 take_pdu(void) { return svc2(SVC_OWNER_SMP_PDU_TAKE, (u32)pdu, sizeof(pdu)); }

int main(void) {
    u32 n, i, rc;
    REG32(UARTE_ENABLE) = 8;
    uart_print("S:BOOT\n");

    /* Four raw PDUs from the bridge: 0x0C PublicKey(X||Y), 0x04 Random(na),
     * 0x04 Random(nb), 0xF1 addresses(a||b). Poll for each in order. */
    for (i = 0; i < 4; i++) {
        for (n = 0; n < 200000 && take_pdu() == 0; n++) { /* wait */ }
        if (n >= 200000) { uart_print("S:pdu:FAIL\n"); for (;;) {} }
        if (i == 0) {
            /* public-key PDU: opcode byte + 64-byte point */
            if (pdu[0] != 0x0C) { uart_print("S:pk:FAIL\n"); for (;;) {} }
            for (n = 0; n < 32; n++) req[36 + n] = pdu[1 + n];
            for (n = 0; n < 32; n++) req[68 + n] = pdu[33 + n];
        } else if (i == 1) {
            for (n = 0; n < 16; n++) req[100 + n] = pdu[1 + n]; /* na */
        } else if (i == 2) {
            for (n = 0; n < 16; n++) req[116 + n] = pdu[1 + n]; /* nb */
        } else {
            if (pdu[0] != 0xF1) { uart_print("S:addr:FAIL\n"); for (;;) {} }
            for (n = 0; n < 7; n++) req[132 + n] = pdu[1 + n];  /* a */
            for (n = 0; n < 7; n++) req[139 + n] = pdu[8 + n];  /* b */
        }
    }
    uart_print("S:pdus:OK\n");

    /* Guest private scalar (mode 2 needs it for ECDH). */
    for (n = 0; n < 32; n++) req[4 + n] = PRIV_BE[n];

    /* Mode 2: DHKey = ECDH(priv, peer public point). */
    req[0] = 2;
    rc = svc2(SVC_OWNER_SMP_DERIVE, (u32)req, 0);
    if (rc != 0) { uart_print("S:dh:FAIL\n"); for (;;) {} }
    for (n = 0; n < 32; n++) req[146 + n] = req[178 + n]; /* DHKey -> f5 input */
    uart_print("S:dh:OK\n");

    /* Mode 3: f5 -> MacKey || LTK. */
    req[0] = 3;
    rc = svc2(SVC_OWNER_SMP_DERIVE, (u32)req, 0);
    if (rc != 0) { uart_print("S:f5:FAIL\n"); for (;;) {} }
    rc = svc2(SVC_OWNER_SMP_STORE_LTK, (u32)(req + 194), 16);
    if (rc != 0) { uart_print("S:store:FAIL\n"); for (;;) {} }
    uart_print("S:LTK:");
    for (n = 0; n < 16; n++) uart_hex(req[194 + n]);
    uart_putc('\n');

    /* Guest posts its own raw DHKey-Check PDU (0x0D + DHKey) to the air
     * side — proof the guest stack is a PDU participant, not a bystander. */
    out_pdu[0] = 0x0D;
    for (n = 0; n < 32; n++) out_pdu[1 + n] = req[146 + n];
    rc = svc2(SVC_OWNER_SMP_PDU_POST, (u32)out_pdu, sizeof(out_pdu));
    if (rc != 0) { uart_print("S:post:FAIL\n"); for (;;) {} }
    uart_print("S:post:OK\nS:ALL-OK\n");
    for (;;) {}
    return 0;
}
extern u32 _estack;
void Reset_Handler(void) __attribute__((naked));
void Reset_Handler(void) {
    __asm__ volatile("ldr r0, =_estack\n" "mov sp, r0\n" "bl main\n" "b .\n");
}
void *_vectors[] __attribute__((section(".vectors"))) = {
    (void *)0x20002000, (void *)Reset_Handler + 1,
};
