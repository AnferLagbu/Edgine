/* LC-2-d: 搜索路径判别库；同一 SONAME 在默认路径 / RUNPATH / LD_LIBRARY_PATH
 * 各放一份，由 ROUTE_VALUE 区分实际命中的目录. */
#ifndef ROUTE_VALUE
#error "ROUTE_VALUE must be defined"
#endif

int lc2d_route(void) {
    return ROUTE_VALUE;
}