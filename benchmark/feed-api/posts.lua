-- GET /posts/:id with ids from all of the seed, so that not every request reads the same row.
local requests, next = {}, 0

function init()
    math.randomseed(1)
    for i = 1, 4096 do
        requests[i] = wrk.format("GET", "/posts/" .. math.random(500000))
    end
end

function request()
    next = next % #requests + 1
    return requests[next]
end
