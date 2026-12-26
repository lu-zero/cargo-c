cmake_minimum_required(VERSION 3.15)
project(example_usage C)

# EXAMPLE_PROJECT_TARGET selects the imported target to link:
# ExampleProject::example-project (shared) or its -static variant.
set(EXAMPLE_PROJECT_TARGET "ExampleProject::example-project" CACHE STRING "Imported target to link")

find_package(example_project 0.1 EXACT REQUIRED)

add_executable(run_tests run_tests.c)
target_link_libraries(run_tests PRIVATE ${EXAMPLE_PROJECT_TARGET})

enable_testing()
add_test(NAME run_tests COMMAND run_tests)
add_test(
  NAME version_contract
  COMMAND "${CMAKE_COMMAND}"
    "-DEXAMPLE_PROJECT_VERSION_FILE=${example_project_DIR}/example_project-config-version.cmake"
    -P "${CMAKE_CURRENT_SOURCE_DIR}/check-version-contract.cmake"
)
