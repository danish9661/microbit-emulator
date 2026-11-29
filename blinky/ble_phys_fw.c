/* Deterministic BLE air model proof: CONNECT -> RSSI_GET (host path-loss
 * link budget) -> AUTHENTICATE (host bond keys) -> CONN_SEC_GET.
 * SVCs: 0x60 enable, 0x8C connect, 0x8E rssi_get, 0x7E authenticate,
 * 0x87 conn_sec_get, 0x61 evt_get. Markers on polled UARTE TXD.
 */
typedef unsigned int u32;
typedef unsigned short u16;
typedef unsigned char u8;
#define REG32(a) (*(volatile u32 *)(a))
#define UARTE_ENABLE 0x40002500u
#define UARTE_TXD    0x4000251Cu
static void putc(char c) { REG32(UARTE_TXD) = (u32)(unsigned char)c; }
static void puts_(const char *s) { while (*s) putc(*s++); }
static void hex2(u8 v) {
    const char *h = "0123456789ABCDEF";
    putc(h[(v >> 4) & 0xF]); putc(h[v & 0xF]);
}
static u32 svc0(u32 n, u32 r0) {
    register u32 a __asm__("r0") = r0;
    register u32 b __asm__("r1") = 0;
    register u32 c __asm__("r2") = 0;
    register u32 d __asm__("r3") = 0;
    __asm__ volatile("svc %[n]" : "+r"(a) : "r"(b), "r"(c), "r"(d), [n] "i"(n) : "memory");
    return a;
}
static u32 svc2(u32 n, u32 r0, u32 r1) {
    register u32 a __asm__("r0") = r0;
    register u32 b __asm__("r1") = r1;
    __asm__ volatile("svc %[n]" : "+r"(a) : "r"(b), [n] "i"(n) : "memory");
    return a;
}
static u8 peer[7] __attribute__((section(".data")));
static u8 evt[64] __attribute__((section(".data")));
static u16 evt_len __attribute__((section(".data")));
static u8 sec[2] __attribute__((section(".data")));
static u8 rssi_val __attribute__((section(".data")));
static int wait_evt(u8 want) {
    int k;
    for (k = 0; k < 50000; k++) {
        evt_len = 64;
        if (svc2(0x61, (u32)evt, (u32)&evt_len) == 0 && evt[0] == want) return 1;
    }
    return 0;
}
int main(void) {
    REG32(UARTE_ENABLE) = 8;
    puts_("P:BOOT\n");
    if (svc0(0x60, 0) != 0) { puts_("P:enable:FAIL\n"); for (;;) {} }
    peer[0] = 1; peer[1] = 0x11; peer[2] = 0x22; peer[3] = 0x33;
    peer[4] = 0x44; peer[5] = 0x55; peer[6] = 0x66;
    if (svc0(0x8C, (u32)peer) != 0) { puts_("P:connect:FAIL\n"); for (;;) {} }
    if (!wait_evt(0x10)) { puts_("P:connected:FAIL\n"); for (;;) {} }
    puts_("P:connected:OK\n");
    if (svc2(0x8E, 1, (u32)&rssi_val) != 0) { puts_("P:rssi:FAIL\n"); for (;;) {} }
    if (!wait_evt(0x1C)) { puts_("P:rssi-evt:FAIL\n"); for (;;) {} }
    puts_("P:RSSI:"); hex2(evt[6]); putc('\n');
    if (svc0(0x7E, 1) != 0) { puts_("P:auth:FAIL\n"); for (;;) {} }
    if (!wait_evt(0x19)) { puts_("P:auth-status:FAIL\n"); for (;;) {} }
    if (!wait_evt(0x1A)) { puts_("P:sec-update:FAIL\n"); for (;;) {} }
    puts_("P:pairing:OK\n");
    sec[0] = 0; sec[1] = 0;
    if (svc2(0x87, 1, (u32)sec) != 0 || sec[0] != 0x21) { puts_("P:sec:FAIL\n"); for (;;) {} }
    puts_("P:SEC:"); hex2(sec[0]); putc('\n');
    puts_("P:ALL-OK\n");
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
