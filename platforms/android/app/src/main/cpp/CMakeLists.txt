cmake_minimum_required(VERSION 3.22.1)
project(heng_jni C)

set(HENG_ROOT "${CMAKE_CURRENT_SOURCE_DIR}/../../../../../..")
set(HENG_INCLUDE_DIR "${HENG_ROOT}/core/include")
set(HENG_CORE_SO "${CMAKE_CURRENT_SOURCE_DIR}/../jniLibs/${ANDROID_ABI}/libheng_core.so")

add_library(heng_core SHARED IMPORTED)
set_target_properties(heng_core PROPERTIES
    IMPORTED_LOCATION "${HENG_CORE_SO}"
    IMPORTED_SONAME "libheng_core.so"
)

add_library(heng_jni SHARED
    heng_jni.c
)

target_include_directories(heng_jni PRIVATE
    "${HENG_INCLUDE_DIR}"
)

find_library(log-lib log)

target_link_libraries(heng_jni
    heng_core
    ${log-lib}
)
