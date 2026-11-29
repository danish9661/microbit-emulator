/* NVMC erase -> program -> readback proof for the micro:bit v2 engine.
 * Prints MB_NVS:<hex word> on UARTE TXD (same polled path as blinky_nrf).
 * The page 0x70000 is in MicroPython's filesystem window, away from the
 * firmware image. Word is 0xCAFEBABE, little-endian in flash.
 */
typedef unsigned int u32;
#define REG32(a) (*(volatile u32 *)(a))
#define NVMC 0x4001E000u
#define UARTE_ENABLE 0x40002500u
#define UARTE_TXD    0x4000251Cu

static void putc(char c) { REG32(UARTE_TXD) = (u32)(unsigned char)c; }
static void puts_(const char *s) { while (*s) putc(*s++); }
static void put_hex(u32 v) {
    int i;
    for (i = 7; i >= 0; i--) {
        u32 n = (v >> (i * 4)) & 0xF;
        putc(n < 10 ? '0' + (char)n : 'A' + (char)(n - 10));
    }
}
static void ready(void) { while ((REG32(NVMC + 0x400) & 1) == 0) {} }

int main(void) {
    u32 got;
    REG32(UARTE_ENABLE) = 8;
    puts_("MB_NVS:");
    ready();
    REG32(NVMC + 0x504) = 2;            /* CONFIG = EEN */
    REG32(NVMC + 0x508) = 0x00070000u;  /* ERASEPAGE */
    ready();
    REG32(NVMC + 0x504) = 1;            /* CONFIG = WEN */
    REG32(0x00070000u) = 0xCAFEBABEu;   /* program one word (AND semantics) */
    ready();
    REG32(NVMC + 0x504) = 0;            /* CONFIG = REN */
    got = REG32(0x00070000u);
    put_hex(got);
    putc('\n');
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
