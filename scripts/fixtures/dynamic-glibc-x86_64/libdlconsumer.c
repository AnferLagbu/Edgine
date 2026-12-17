/* LC-2-b GLOBAL: 引用 provider 的符号但不声明 DT_NEEDED；
 * 只有 provider 以 RTLD_GLOBAL 装载后，本对象才能解析 probe_global_value。 */
extern int probe_global_value(void);

int probe_consumer_value(void) {
    return probe_global_value() + 1;
}