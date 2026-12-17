/* LC-2-b MISSING_DEP: 链接时依赖 libdlmissingdep.so.1，但运行期故意不放置该依赖。 */
extern int probe_fake_dep(void);

int probe_missing_caller(void) {
    return probe_fake_dep();
}