-- For coroutines.v2: an error inside a coroutine.wrap, in a loaded module.
local M = {}
function M.lines()
  return coroutine.wrap(function()
    coroutine.yield("one")
    error("disk gone")
  end)
end
return M
