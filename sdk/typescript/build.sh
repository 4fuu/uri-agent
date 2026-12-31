set -eu
headers=${NODE_INCLUDE_DIR:-$(node -p 'require("node:path").resolve(process.execPath, "../../include/node")')}
lib=$(realpath "${CARGO_TARGET_DIR:-../uat-ffi/target}/debug")
"${CXX:-c++}" -std=c++17 -Wall -Wextra -Werror -shared -fPIC -pthread \
  -I"$headers" -Inode_modules/node-addon-api -I../uat-ffi/include \
  binding.cc -L"$lib" -Wl,-rpath,"$lib" -Wl,-z,nodelete -luat_ffi -o dist/uat.node
