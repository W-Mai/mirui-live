/* rwtext_hook.x — ESP32-C3 compact hot-path IRAM placement (~15–25 KiB).
 * RISC-V does not separate literal pools, so only .text.* patterns are needed.
 * Kept tight so main stack stays >= 32 KiB alongside BLE and the 32 KiB static framebuffer.
 */
*(.text.*5mirui6render7texture6pixels*)
*(.text.*5mirui6render8backends2sw5label*draw_binary*)
*(.text.*5mirui6render8backends2sw9rect_fill*)
*(.text.*5mirui2ui6layout4flex*compute_node*)
