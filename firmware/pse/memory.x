/* The PSE's L2 SRAM: 1 MiB at 0x6000_0000 (Intel's pse.dtsi, rtos-if-drivers,
   branch zephyr-pse). Code first, then data, the stack at the top of RAM.
   Stays clear of the TCMs (ICCM at 0x0, DCCM at 0x2004_0000) and of the AON
   RAM at 0x7000_0000, where Intel's bringup stage runs. */
MEMORY
{
  FLASH : ORIGIN = 0x60000000, LENGTH = 512K
  RAM   : ORIGIN = 0x60080000, LENGTH = 512K
}
