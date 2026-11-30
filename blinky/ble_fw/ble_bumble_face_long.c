/* Bumble air-bridge BLE face: ENABLE -> CONNECT -> GATT READ (battery
 * handle 0x10) -> GATT WRITE (NUS_RX handle 0x15) -> markers.
 * Same SVC numbers and event IDs as the owner conformance images;
 * compiled with the documented xpack GCC flags + blinky/link_c_nrf.ld.
 */
typedef unsigned int u32;
typedef unsigned short u16;
typedef unsigned char u8;
#define REG32(a) (*(volatile u32 *)(a))
#define UARTE_ENABLE 0x40002500u
#define UARTE_TXD    0x4000251Cu

static void uart_putc(char c) { REG32(UARTE_TXD) = (u32)(u8)c; }
static void uart_print(const char *s) { while (*s) uart_putc(*s++); }
static void uart_dec(u32 v) {
    char b[12]; int n = 0;
    if (!v) b[n++] = '0';
    while (v) { b[n++] = '0' + (char)(v % 10); v /= 10; }
    while (n) uart_putc(b[--n]);
}
static u32 svc0(u32 num) {
    register u32 r0 __asm__("r0") = 0;
    register u32 r1 __asm__("r1") = 0;
    register u32 r2 __asm__("r2") = 0;
    register u32 r3 __asm__("r3") = 0;
    __asm__ volatile("svc %[n]" : "+r"(r0) : "r"(r1), "r"(r2), "r"(r3), [n] "i"(num) : "memory");
    return r0;
}
static u32 svc1(u32 num, u32 r0) {
    register u32 a __asm__("r0") = r0;
    __asm__ volatile("svc %[n]" : "+r"(a) : [n] "i"(num) : "memory");
    return a;
}
static u32 svc2(u32 num, u32 r0, u32 r1) {
    register u32 a __asm__("r0") = r0;
    register u32 b __asm__("r1") = r1;
    __asm__ volatile("svc %[n]" : "+r"(a) : "r"(b), [n] "i"(num) : "memory");
    return a;
}
static u32 svc3(u32 num, u32 r0, u32 r1, u32 r2) {
    register u32 a __asm__("r0") = r0;
    register u32 b __asm__("r1") = r1;
    register u32 c __asm__("r2") = r2;
    __asm__ volatile("svc %[n]" : "+r"(a) : "r"(b), "r"(c), [n] "i"(num) : "memory");
    return a;
}

static u8 peer[7] __attribute__((section(".data")));
static u8 evt[64] __attribute__((section(".data")));
static u16 evt_len __attribute__((section(".data")));
static u8 read_val[1] __attribute__((section(".data")));
static u16 roff[2] __attribute__((section(".data")));
static u8 wbytes[1] __attribute__((section(".data")));
static u8 wparams[12] __attribute__((section(".data")));

static u32 wait_evt(u16 want) {
    int spins;
    for (spins = 0; spins < 500000; spins++) {
        evt_len = 64;
        if (svc2(0x61, (u32)evt, (u32)&evt_len) == 0 && evt[0] == (u8)want && evt[1] == (u8)(want >> 8))
            return 1;
    }
    return 0;
}

int main(void) {
    REG32(UARTE_ENABLE) = 8;
    uart_print("B:BOOT\n");
    if (svc0(0x60) != 0) { uart_print("B:enable:FAIL\n"); for (;;) {} }
    uart_print("B:enable:OK\n");
    peer[0] = 1; peer[1] = 0x11; peer[2] = 0x22; peer[3] = 0x33;
    peer[4] = 0x44; peer[5] = 0x55; peer[6] = 0x66;
    if (svc1(0x8C, (u32)peer) != 0) { uart_print("B:connect:FAIL\n"); for (;;) {} }
    uart_print("B:connect:OK\n");
    if (!wait_evt(0x10)) { uart_print("B:connected:FAIL\n"); for (;;) {} }
    uart_print("B:connected:OK\n");
    roff[0] = 0; roff[1] = 0;
    if (svc3(0x96, 1, 0x10, 0) != 0) { uart_print("B:read:FAIL\n"); for (;;) {} }
    uart_print("B:read:OK\n");
    if (!wait_evt(0x36)) { uart_print("B:rsp:FAIL\n"); for (;;) {} }
    uart_print("B:rsp:"); uart_dec(evt[16]); uart_putc('\n');
    wbytes[0] = 0x5A;
    wparams[0] = 1; wparams[1] = 0;
    wparams[2] = 0x15; wparams[3] = 0;
    wparams[4] = 0; wparams[5] = 0;
    wparams[6] = 1; wparams[7] = 0;
    *(u32 *)&wparams[8] = (u32)wbytes;
    if (svc2(0x98, 1, (u32)wparams) != 0) { uart_print("B:write:FAIL\n"); for (;;) {} }
    uart_print("B:write:OK\n");
    if (!wait_evt(0x38)) { uart_print("B:wrsp:FAIL\n"); for (;;) {} }
    uart_print("B:wrsp:OK\n");
    uart_print("B:ALL-OK\n");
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
