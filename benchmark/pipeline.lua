-- wrk -s pipeline.lua URL -- DEPTH: sends DEPTH requests at a time.
init = function(args)
   request_batch = string.rep(wrk.format(), tonumber(args[1]))
end

request = function()
   return request_batch
end
