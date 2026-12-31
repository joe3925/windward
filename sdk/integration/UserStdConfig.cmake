if(NOT CMAKE_SYSTEM_NAME STREQUAL "Windward" OR NOT WINDWARD_SDK_VERSION STREQUAL "@VERSION@")
    set(UserStd_FOUND FALSE)
    set(UserStd_NOT_FOUND_MESSAGE "Configure a new build directory with --toolchain ${CMAKE_CURRENT_LIST_DIR}/windward.cmake")
    return()
endif()

if(NOT WINDWARD_RUNTIME STREQUAL "std")
    set(UserStd_FOUND FALSE)
    set(UserStd_NOT_FOUND_MESSAGE "Configure a new build directory with -DWINDWARD_RUNTIME=std")
    return()
endif()

include(CMakeFindDependencyMacro)
find_dependency(UserAPI CONFIG)

if(NOT TARGET UserStd::user_std)
    add_library(UserStd::user_std SHARED IMPORTED)
    set_target_properties(UserStd::user_std PROPERTIES
        IMPORTED_IMPLIB "${WINDWARD_SDK_ROOT}/Lib/${WINDWARD_SDK_MAJOR}/um/${WINDWARD_ARCH}/user_std.lib"
        INTERFACE_INCLUDE_DIRECTORIES "${WINDWARD_SDK_ROOT}/Include/${WINDWARD_SDK_MAJOR}/std"
        INTERFACE_LINK_LIBRARIES UserAPI::user_api)
endif()
