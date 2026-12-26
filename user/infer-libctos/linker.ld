/* EL0 infer-libctos payload. Load VA must match paging::EL0_PAGE (0x80002000). */
/* ADR-097: .rodata shares the ELF-header page at 0x80000000 (RO + NX).
   .text is alone on EL0_PAGE (XO). No .data / .bss pages. */
ENTRY(_start)

SECTIONS
{
    . = 0x80000000 + SIZEOF_HEADERS;

    .rodata : {
        *(.rodata .rodata.*)
    }

    . = 0x80002000;

    .text : {
        KEEP(*(.text.boot))
        *(.text .text.*)
    }

    .data : {
        *(.data .data.*)
    }

    .bss : {
        *(.bss .bss.*)
        *(COMMON)
    }

    /DISCARD/ : {
        *(.comment)
        *(.note*)
        *(.eh_frame*)
        *(.ARM.exidx*)
    }
}
