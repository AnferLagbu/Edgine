/* LC-2-b GLOBAL: 提供 RTLD_GLOBAL 符号提升用的全局符号，不依赖 libc。 */
int probe_global_value(void) {
    return 41;
}