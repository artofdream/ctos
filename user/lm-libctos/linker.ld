/* EL0 lm-libctos payload (ADR-124; layout updated by ADR-127).
   - lm-ro   [0x80010000, 0x80020000): ELF headers + .rodata (EL0 RO + NX)
   - lm-text [0x80020000, 0x80058000): .text (EL0 XO + PXN)
   - lm-rw   [0x80058000, 0x800f8000): .data + .bss (EL0 RW + NX; stack at top)
   - lm-model[0x800f8000, 0x80178000): kernel-mapped read-only GGUF model (EL0 RO + NX)
*/
ENTRY(_start)

SECTIONS
{
    . = 0x80010000 + SIZEOF_HEADERS;

    .rodata : {
        *(.rodata .rodata.*)
    }

    . = 0x80020000;

    .text : {
        KEEP(*(.text.boot))
        *(.text .text.*)
    }

    . = 0x80058000;

    .data : {
        *(.data .data.*)
    }

    .bss (NOLOAD) : {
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
