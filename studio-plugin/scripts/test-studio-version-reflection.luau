--!strict

local fs = require("@lune/fs")
local luau = require("@lune/luau")
local serde = require("@lune/serde")

local LiveReflection = require("../src/Lib/Dom/LiveReflection")
local ProtectedProperties = require("../src/Lib/Dom/ProtectedProperties")

local function loadModule(path: string, scriptChildren: { [string]: any }, carbon: { [string]: any }): any
	local fakeScript = table.clone(scriptChildren)
	fakeScript.FindFirstAncestor = function()
		return carbon
	end
	return luau.load(fs.readFile(path), {
		debugName = path,
		environment = {
			script = fakeScript,
			require = function(module)
				return module
			end,
		},
	})()
end

local httpService = {
	JSONDecode = function(_, text: string)
		return serde.decode("json", text)
	end,
}
local runtimeServices = {
	get = function()
		return httpService
	end,
}

local function apiDump(className: string): string
	return serde.encode("json", {
		Classes = {
			{ Name = "Instance", Superclass = "<<<ROOT>>>", Members = {} },
			{ Name = className, Superclass = "Instance", Members = {} },
		},
		Enums = {},
	})
end

local Dom = loadModule("src/Lib/Dom/init.luau", {
	Error = {},
	EncodedValue = {},
	PropertyDescriptor = {},
	ProtectedProperties = ProtectedProperties,
	LiveReflection = LiveReflection,
}, { RuntimeServices = runtimeServices, TransientMetadata = {} })

-- Studio updates itself while `carbon serve` runs. The connection must not depend
-- on both sides naming the same build, whichever of them is newer.
for _, case in
	{
		{ served = { 0, 751, 0, 7511598 }, studio = "0.752.400.7521760", className = "ServedByOlderStudio" },
		{ served = { 0, 752, 400, 7521760 }, studio = "0.752.400.7521760", className = "ServedBySameStudio" },
		{ served = { 2, 1, 0, 1 }, studio = "0.999.0.9990001", className = "ServedByNewerStudio" },
	}
do
	local success, result = pcall(Dom.applyReflection, case.served, apiDump(case.className), case.studio)
	assert(success, `Studio {case.studio} was refused: {tostring(result)}`)
	assert(Dom.hasClass(case.className), `Studio {case.studio} did not receive the served reflection`)
end

-- The server can only answer with the connecting Studio's own API when it is told
-- which Studio is asking.
local requestedUrl = nil
local Client = loadModule("src/Client/init.luau", {
	Http = {
		get = function(url: string)
			requestedUrl = url
			return {
				andThen = function() end,
			}
		end,
	},
	Error = {},
	PollLoop = {},
	RequestPolicy = {},
	InstanceIdentity = {},
}, {
	RuntimeServices = runtimeServices,
	Packages = { Promise = {} },
	Types = {},
	Place = {},
	Log = { trace = function() end },
})
Client.fetchReflection(setmetatable({ host = "localhost", port = 8000 }, Client), "0.752.400.7521760")
assert(
	requestedUrl == "http://localhost:8000/reflection?studioVersion=0.752.400.7521760",
	`the reflection request must name the connecting Studio, got {tostring(requestedUrl)}`
)

print("PASS: Studio connects with any version and asks for its own reflection")
