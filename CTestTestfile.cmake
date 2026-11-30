get_filename_component(manifest "${CMAKE_CURRENT_LIST_FILE}" REALPATH)
get_filename_component(workspace "${manifest}" DIRECTORY)
set(al1s_smoke_only TRUE)
include("${workspace}/automation-tests/CTestTestfile.cmake")
