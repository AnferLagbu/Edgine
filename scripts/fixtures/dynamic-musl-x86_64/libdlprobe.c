/* LC-1-b: 供真实 musl dlopen 装载的最小共享对象。
 *
 * 只依赖 libc（单级 NEEDED），用于验证 musl loader 在已加载 libc 的前提下
 * 解析共享对象的依赖与符号；多级 NEEDED 留给 LC-2。全局变量故意保留初值，
 * 用于观察 dlclose 的 musl no-op 语义。 */
#include <string.h>

int probe_counter = 5;

int probe_add(int value) {
    probe_counter += value;
    return probe_counter;
}

int probe_get(void) {
    return probe_counter;
}

int probe_strlen(const char *text) {
    return (int)strlen(text);
}
