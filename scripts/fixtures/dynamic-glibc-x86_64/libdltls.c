/* LC-2-b TLS_UNLOAD: 模块级 __thread 状态，dlclose 后重新装载应回到初值。 */
__thread int probe_tls_counter = 10;

int probe_tls_get(void) {
    return probe_tls_counter;
}

int probe_tls_add(int value) {
    probe_tls_counter += value;
    return probe_tls_counter;
}