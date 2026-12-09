-- Optional Rex integration for Baro.
-- Load from ~/.config/rex/init.lua with:
--   dofile(os.getenv("HOME") .. "/repos/baro/contrib/rex/baro.lua")

rex.action{
  name = "baro_overlay",
  title = "Open Baro in Floating Layer",
  category = "Monitoring",
  args = { host = "string?", demo = "boolean?" },
  run = function(ctx, args)
    local cmd = "baro"
    if args and args.demo then
      cmd = cmd .. " --demo"
    end
    local layer, err = rex.session.new_layer{
      session_id = ctx.session_id,
      bounds = { 0.10, 0.10, 0.80, 0.80 },
      focus = true,
      layout = rex.layout.block{
        flavor = "com.superlogical.terminal.shell",
        label = "baro",
        options = { command = cmd },
      },
    }
    if err ~= nil then error(err, 0) end
    return { layer_id = layer.layer_id, block_ids = layer.block_ids }
  end,
}

rex.bind("ctrl+shift+m", "baro_overlay")
