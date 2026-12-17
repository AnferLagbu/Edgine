/* LC-2-b CTOR_DTOR: 被依赖对象的构造/析构日志写入主程序导出的 dlprobe_append。 */
extern void dlprobe_append(char c);

int probe_dep_value = 7;

void __attribute__((constructor)) probe_dep_ctor(void) {
    dlprobe_append('A');
}

void __attribute__((destructor)) probe_dep_dtor(void) {
    dlprobe_append('a');
}