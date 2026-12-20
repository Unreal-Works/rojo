local RunService = game:GetService("RunService")
local SerializationService = game:GetService("SerializationService")

local Packages = script.Parent.Parent.Packages
local Log = require(Packages.Log)

local DEBOUNCE_SECONDS = 0.4

local IGNORED_CLASSES = {
	Camera = true,
	Terrain = true,
}

local CONTAINER_CLASSES = {
	Folder = true,
	Configuration = true,
	StarterPlayerScripts = true,
	StarterCharacterScripts = true,
}

local function shouldTrackInstance(instance)
	if instance == game then
		return false
	end
	if IGNORED_CLASSES[instance.ClassName] then
		return false
	end
	-- Allow developers to opt individual instances out of syncback.
	if instance:GetAttribute("EviSync") == false then
		return false
	end
	return true
end

local function isContainer(instance)
	if instance == game then
		return true
	end
	if CONTAINER_CLASSES[instance.ClassName] then
		return true
	end
	if instance:IsA("LuaSourceContainer") then
		return true
	end
	if instance.Parent == game then
		local ok, service = pcall(game.GetService, game, instance.ClassName)
		if ok and service == instance then
			return true
		end
	end
	return false
end

local function resolveSyncUnit(instance)
	local current = instance
	while current.Parent ~= nil and current.Parent ~= game and not isContainer(current.Parent) do
		current = current.Parent
	end
	return current
end

local function buildParentPath(instance)
	local path = {}
	local current = instance.Parent
	while current ~= nil and current ~= game do
		table.insert(path, 1, current.Name)
		current = current.Parent
	end
	return path
end

local EviSyncback = {}
EviSyncback.__index = EviSyncback

function EviSyncback.new(apiContext, instanceMap)
	local self = {
		__apiContext = apiContext,
		__instanceMap = instanceMap,
		__running = false,
		__pausedDepth = 0,
		__connections = {},
		__trackedNames = {},
		__pendingOldNames = {},
		__dirtyTimers = {},
	}

	return setmetatable(self, EviSyncback)
end

function EviSyncback:start()
	if self.__running then
		return
	end
	self.__running = true

	Log.info("Starting evi DataModel syncback watcher")
	self:refreshTracked()
end

-- Pick up any instances currently known to Rojo's instanceMap as well as their descendants.
function EviSyncback:refreshTracked()
	if not self.__running then
		return
	end

	for instance in pairs(self.__instanceMap.fromInstances) do
		if shouldTrackInstance(instance) then
			self:__trackSubtree(instance)
		end
	end
end

function EviSyncback:stop()
	if not self.__running then
		return
	end
	self.__running = false

	for _, thread in pairs(self.__dirtyTimers) do
		task.cancel(thread)
	end
	table.clear(self.__dirtyTimers)
	table.clear(self.__pendingOldNames)
	table.clear(self.__trackedNames)

	for instance, list in pairs(self.__connections) do
		for _, connection in ipairs(list) do
			connection:Disconnect()
		end
		self.__connections[instance] = nil
	end
end

-- Pause event handling while Rojo applies incoming patches to avoid echoing them back.
function EviSyncback:beginSuppressed()
	self.__pausedDepth += 1
end

function EviSyncback:endSuppressed()
	if self.__pausedDepth > 0 then
		self.__pausedDepth -= 1
	end
end

function EviSyncback:__canSync()
	if not self.__running then
		return false
	end
	if self.__pausedDepth > 0 then
		return false
	end
	if RunService:IsRunning() then
		return false
	end
	return true
end

function EviSyncback:__trackSubtree(root)
	self:__trackInstance(root)
	for _, descendant in root:GetDescendants() do
		self:__trackInstance(descendant)
	end
end

function EviSyncback:__trackInstance(instance)
	if self.__connections[instance] ~= nil then
		return
	end
	if not shouldTrackInstance(instance) then
		return
	end

	self.__trackedNames[instance] = instance.Name

	local conns = {
		instance:GetPropertyChangedSignal("Name"):Connect(function()
			local oldName = self.__trackedNames[instance]
			local newName = instance.Name
			self.__trackedNames[instance] = newName

			local unit = resolveSyncUnit(instance)
			if unit == instance and oldName ~= nil and oldName ~= newName then
				if self.__pendingOldNames[unit] == nil then
					self.__pendingOldNames[unit] = oldName
				end
			end
			self:__scheduleSync(unit)
		end),
		instance.Changed:Connect(function(property)
			if property == "Name" or property == "Parent" then
				return
			end
			self:__scheduleSync(resolveSyncUnit(instance))
		end),
		instance.AttributeChanged:Connect(function()
			self:__scheduleSync(resolveSyncUnit(instance))
		end),
		instance.ChildAdded:Connect(function(child)
			if not shouldTrackInstance(child) then
				return
			end
			self:__trackSubtree(child)
			if isContainer(instance) then
				self:__scheduleSync(resolveSyncUnit(child))
			else
				self:__scheduleSync(resolveSyncUnit(instance))
			end
		end),
		instance.ChildRemoved:Connect(function(child)
			local lastName = self.__trackedNames[child] or child.Name
			local childId = self.__instanceMap.fromInstances[child]
			self:__untrackSubtree(child)

			if not self:__canSync() then
				return
			end

			if isContainer(instance) then
				local parentId = self.__instanceMap.fromInstances[instance]
				local parentPath = buildParentPath(instance)
				table.insert(parentPath, instance.Name)
				self.__apiContext:eviRemoveInstance({
					instanceId = childId,
					parentId = parentId,
					parentPath = parentPath,
					name = lastName,
				}):catch(function(err)
					Log.warn("Failed to remove synced instance {}: {}", lastName, err)
				end)
			else
				self:__scheduleSync(resolveSyncUnit(instance))
			end
		end),
	}

	self.__connections[instance] = conns
end

function EviSyncback:__untrackSubtree(instance)
	for _, descendant in instance:GetDescendants() do
		self:__untrackInstance(descendant)
	end
	self:__untrackInstance(instance)
end

function EviSyncback:__untrackInstance(instance)
	local pending = self.__dirtyTimers[instance]
	if pending ~= nil then
		task.cancel(pending)
		self.__dirtyTimers[instance] = nil
	end
	self.__pendingOldNames[instance] = nil
	self.__trackedNames[instance] = nil

	local conns = self.__connections[instance]
	if conns ~= nil then
		for _, connection in ipairs(conns) do
			connection:Disconnect()
		end
		self.__connections[instance] = nil
	end
end

function EviSyncback:__scheduleSync(unit)
	if not self:__canSync() then
		return
	end
	if unit == nil or unit == game or not shouldTrackInstance(unit) then
		return
	end

	local existing = self.__dirtyTimers[unit]
	if existing ~= nil then
		task.cancel(existing)
	end

	self.__dirtyTimers[unit] = task.delay(DEBOUNCE_SECONDS, function()
		self.__dirtyTimers[unit] = nil
		local oldName = self.__pendingOldNames[unit]
		self.__pendingOldNames[unit] = nil

		if not self:__canSync() then
			return
		end
		if unit.Parent == nil then
			return
		end
		self:__flushInstance(unit, oldName)
	end)
end

function EviSyncback:__flushInstance(unit, oldName)
	local ok, modelBuffer = pcall(function()
		return SerializationService:SerializeInstancesAsync({ unit })
	end)

	if not ok or modelBuffer == nil then
		Log.warn("Could not serialize instance {}: {}", unit:GetFullName(), tostring(modelBuffer))
		return
	end

	local parent = unit.Parent
	local instanceId = self.__instanceMap.fromInstances[unit]
	local parentId = if parent ~= nil then self.__instanceMap.fromInstances[parent] else nil

	self.__apiContext:eviSyncbackInstance({
		instanceId = instanceId,
		parentId = parentId,
		parentPath = buildParentPath(unit),
		name = unit.Name,
		oldName = oldName,
		className = unit.ClassName,
		modelContents = modelBuffer,
	}):catch(function(err)
		Log.warn("Failed to sync instance {} to evi: {}", unit:GetFullName(), err)
	end)
end

return EviSyncback
