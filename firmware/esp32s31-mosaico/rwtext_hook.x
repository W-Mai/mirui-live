/* Keep Core 1 entry stub adjacent to its impl so R_RISCV_JAL stays within +/-1 MiB on 5 MB images. */
*(.text.*start_core1_init*)

/* Entire mirvm bytecode dispatch loop in 320 MHz 0-wait-state HP SRAM (~67 KiB).
 * Keep `mirvm::fast` (one-shot module decode/drop) in Flash/PSRAM to preserve HP SRAM `.stack`. */
*(.text.*5mirvm4exec*)

/* Hot mirui software rasterizer, path AET, paint walk, and Geist glyph loops in 320 MHz 0-wait-state HP SRAM.
 * Keep cold stroke-offset / i128 polygon-join helpers out of HP SRAM so `.stack` stays >= 60 KiB. */
*(.text.*5mirui6render7texture6pixels*)
*(.text.*5mirui6render6raster*flatten_into*)
*(.text.*5mirui6render6raster*prepare_edges_aet*)
*(.text.*5mirui6render6raster*accumulate_row_aet*)
*(.text.*5mirui6render6raster*sort_crossings*)
*(.text.*5mirui6render6raster*merge_sort*)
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

/* Hot mirui-sprite-stack 3D FPU W-buffer RGB565 scanline loops in 320 MHz 0-wait-state HP SRAM (~2.5 KiB). */
*(.text.*solid_tri_f32_wbuf_565_inner*)
*(.text.*textured_tri_f32_wbuf_565_inner*)
