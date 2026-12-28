/* Keep Core 1 entry stub adjacent to its impl so R_RISCV_JAL stays within +/-1 MiB on 5 MB images. */
*(.text.*start_core1_init*)

/* Entire mirvm bytecode dispatch loop in 320 MHz 0-wait-state HP SRAM (~74 KiB). */
*(.text.*5mirvm4exec*)
*(.text.*5mirvm4fast*)

/* Hot mirui software rasterizer, path AET, paint walk, and Geist glyph loops in 320 MHz 0-wait-state HP SRAM. */
*(.text.*5mirui6render7texture6pixels*)
*(.text.*5mirui6render6raster*)
*(.text.*5mirui6render8backends2sw9rect_fill*)
*(.text.*5mirui6render8backends2sw11rect_stroke*)
*(.text.*5mirui6render8backends2sw3arc*)
*(.text.*5mirui6render8backends2sw4line*)
*(.text.*dispatch_line*)
*(.text.*5mirui6render8backends2sw5label*)
*(.text.*5mirui6render8backends2sw9blit_fast*)
*(.text.*draw_visible_tree_offset*)
*(.text.*enter_node_content*)
*(.text.*__fn_sin_deg*)
*(.text.*__fn_cos_deg*)
*(.text.*__fn_line*)
*(.text.*5mirui2ui6layout4flex*compute_node*)
