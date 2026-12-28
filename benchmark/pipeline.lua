-- wrk -s pipeline.lua URL -- LOAD: sends LOAD requests at a time, or with LOAD = browser one
-- request at a time with the 13 headers of a browser instead of only `Host`.
local browser = {
   ["Connection"] = "keep-alive",
   ["sec-ch-ua"] = '"Chromium";v="130", "Google Chrome";v="130", "Not?A_Brand";v="99"',
   ["sec-ch-ua-mobile"] = "?0",
   ["sec-ch-ua-platform"] = '"macOS"',
   ["Upgrade-Insecure-Requests"] = "1",
   ["User-Agent"] = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36",
   ["Accept"] = "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8",
   ["Sec-Fetch-Site"] = "none",
   ["Sec-Fetch-Mode"] = "navigate",
   ["Accept-Encoding"] = "gzip, deflate, br, zstd",
   ["Accept-Language"] = "en-US,en;q=0.9,vi;q=0.8",
   ["Cookie"] = "session=0123456789abcdef0123456789abcdef; theme=dark",
}

init = function(args)
   if args[1] == "browser" then
      for name, value in pairs(browser) do
         wrk.headers[name] = value
      end
   end
   request_batch = string.rep(wrk.format(), tonumber(args[1]) or 1)
end

request = function()
   return request_batch
end
