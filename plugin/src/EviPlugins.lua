--[[
	Runs the Studio side of the project's evi plugins.

	`evi dev` sends each plugin as a model with a ModuleScript named `studio` in
	it, which returns a function. That function gets called once the place is in
	sync, and what it returns gets called when the session ends or the plugin's
	files change.

	This also tells the game where the server is, through an attribute on the
	module that evi puts in ReplicatedStorage for `require("@evi")`. Playtests
	copy it along with the rest of the place.
]]

local ReplicatedStorage = game:GetService("ReplicatedStorage")
local RunService = game:GetService("RunService")
local SerializationService = game:GetService("SerializationService")

local Packages = script.Parent.Parent.Packages
local Log = require(Packages.Log)

local plugin = plugin or script:FindFirstAncestorWhichIsA("Plugin")

local POLL_SECONDS = 2
local GAME_MODULE = "evi"
local URL_ATTRIBUTE = "Url"

local EviPlugins = {}
EviPlugins.__index = EviPlugins

function EviPlugins.new(apiContext)
	return setmetatable({
		__apiContext = apiContext,
		__session = nil,
		__running = {},
		__gameModule = nil,
	}, EviPlugins)
end

function EviPlugins:start()
	if self.__session ~= nil or not RunService:IsEdit() then
		return
	end

	local session = {}
	self.__session = session

	task.spawn(function()
		local version = nil
		while true do
			local ok, response = self.__apiContext:eviPlugins(version):await()
			if self.__session ~= session then
				return
			end

			if not ok then
				Log.debug("Could not ask evi for plugins: {}", response)
			else
				self:__setUrl()
				if response.version ~= version then
					version = response.version
					self:__stopPlugins()
					for _, info in response.plugins do
						self:__run(info)
					end
				end
			end

			task.wait(POLL_SECONDS)
			if self.__session ~= session then
				return
			end
		end
	end)
end

function EviPlugins:stop()
	self.__session = nil
	self:__stopPlugins()

	if self.__gameModule ~= nil then
		self.__gameModule:SetAttribute(URL_ATTRIBUTE, nil)
		self.__gameModule = nil
	end
end

function EviPlugins:__setUrl()
	local module = ReplicatedStorage:FindFirstChild(GAME_MODULE)
	if module == nil or not module:IsA("ModuleScript") then
		return
	end
	self.__gameModule = module
	module:SetAttribute(URL_ATTRIBUTE, self.__apiContext:url())
end

function EviPlugins:__run(info)
	local ok, err = pcall(function()
		local folder = SerializationService:DeserializeInstancesAsync(info.model)[1]
		folder.Parent = script

		local entry = { folder = folder, name = info.name, cleanup = nil, stopped = false }
		table.insert(self.__running, entry)

		Log.info("Running evi plugin '{}'", info.name)
		-- On its own thread, so that a plugin that waits doesn't hold up the others.
		task.spawn(function()
			local ran, result = xpcall(function()
				local main = require(folder.studio)
				if type(main) ~= "function" then
					error("studio.luau has to return a function", 0)
				end
				return main({
					name = info.name,
					options = info.options,
					plugin = plugin,
					url = self.__apiContext:url(),
				})
			end, debug.traceback)

			if not ran then
				Log.warn("evi plugin '{}' stopped: {}", info.name, result)
			elseif type(result) == "function" then
				entry.cleanup = result
				if entry.stopped then
					self:__clean(entry)
				end
			end
		end)
	end)
	if not ok then
		Log.warn("Could not load evi plugin '{}': {}", info.name, err)
	end
end

function EviPlugins:__clean(entry)
	local cleanup = entry.cleanup
	entry.cleanup = nil
	if cleanup ~= nil then
		local ok, err = xpcall(cleanup, debug.traceback)
		if not ok then
			Log.warn("evi plugin '{}' failed to clean up: {}", entry.name, err)
		end
	end
end

function EviPlugins:__stopPlugins()
	local running = self.__running
	self.__running = {}
	for _, entry in running do
		entry.stopped = true
		self:__clean(entry)
		entry.folder:Destroy()
	end
end

return EviPlugins
