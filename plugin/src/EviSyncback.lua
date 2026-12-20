local RunService = game:GetService("RunService")
local SerializationService = game:GetService("SerializationService")

local Packages = script.Parent.Parent.Packages
local Log = require(Packages.Log)

local DEBOUNCE_SECONDS = 0.4

local IGNORED_CLASSES = {
	Camera = true,
	Terrain = true,
}

local function shouldTrackInstance(instance)
	if IGNORED_CLASSES[instance.ClassName] then
		return false
	end

	-- Allow developers to opt individual workspace children out of syncback.
	if instance:GetAttribute("EviSync") == false then
		return false
	end

	return true
end

local EviSyncback = {}
EviSyncback.__index = EviSyncback

function EviSyncback.new(apiContext)
	local self = {
		__apiContext = apiContext,
		__running = false,
		__pausedDepth = 0,
		__connections = {},
		__childConnections = {},
		__descendantConnections = {},
		__trackedNames = {},
		__dirtyTimers = {},
	}

	return setmetatable(self, EviSyncback)
end

function EviSyncback:start()
	if self.__running then
		return
	end
	self.__running = true

	Log.info("Starting evi Workspace syncback watcher")

	for _, child in workspace:GetChildren() do
		self:__trackChild(child)
	end

	table.insert(
		self.__connections,
		workspace.ChildAdded:Connect(function(child)
			self:__trackChild(child)
			self:__scheduleSync(child)
		end)
	)

	table.insert(
		self.__connections,
		workspace.ChildRemoved:Connect(function(child)
			self:__untrackChild(child)
			if self:__canSync() then
				local lastName = self.__trackedNames[child] or child.Name
				self.__trackedNames[child] = nil
				self.__apiContext:eviRemoveModel(lastName):catch(function(err)
					Log.warn("Failed to remove synced workspace model {}: {}", lastName, err)
				end)
			else
				self.__trackedNames[child] = nil
			end
		end)
	)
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

	for _, connection in ipairs(self.__connections) do
		connection:Disconnect()
	end
	table.clear(self.__connections)

	for instance, list in pairs(self.__descendantConnections) do
		for _, connection in ipairs(list) do
			connection:Disconnect()
		end
		self.__descendantConnections[instance] = nil
	end
	for instance, list in pairs(self.__childConnections) do
		for _, connection in ipairs(list) do
			connection:Disconnect()
		end
		self.__childConnections[instance] = nil
	end
	table.clear(self.__trackedNames)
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

function EviSyncback:__trackChild(child)
	if self.__childConnections[child] ~= nil then
		return
	end
	if not shouldTrackInstance(child) then
		return
	end

	self.__trackedNames[child] = child.Name

	local conns = {
		child:GetPropertyChangedSignal("Name"):Connect(function()
			local oldName = self.__trackedNames[child]
			local newName = child.Name
			self.__trackedNames[child] = newName

			if self:__canSync() and oldName ~= nil and oldName ~= newName then
				self.__apiContext:eviRemoveModel(oldName):catch(function(err)
					Log.warn("Failed to remove renamed workspace model {}: {}", oldName, err)
				end)
			end
			self:__scheduleSync(child)
		end),
		child.Changed:Connect(function()
			self:__scheduleSync(child)
		end),
		child.DescendantAdded:Connect(function(descendant)
			self:__trackDescendant(child, descendant)
			self:__scheduleSync(child)
		end),
		child.DescendantRemoving:Connect(function(descendant)
			self:__untrackDescendant(descendant)
			self:__scheduleSync(child)
		end),
		child.AttributeChanged:Connect(function()
			self:__scheduleSync(child)
		end),
	}

	self.__childConnections[child] = conns

	for _, descendant in child:GetDescendants() do
		self:__trackDescendant(child, descendant)
	end
end

function EviSyncback:__trackDescendant(rootChild, descendant)
	if self.__descendantConnections[descendant] ~= nil then
		return
	end

	self.__descendantConnections[descendant] = {
		descendant.Changed:Connect(function()
			self:__scheduleSync(rootChild)
		end),
		descendant.AttributeChanged:Connect(function()
			self:__scheduleSync(rootChild)
		end),
	}
end

function EviSyncback:__untrackDescendant(descendant)
	local conns = self.__descendantConnections[descendant]
	if conns ~= nil then
		for _, connection in ipairs(conns) do
			connection:Disconnect()
		end
		self.__descendantConnections[descendant] = nil
	end
end

function EviSyncback:__untrackChild(child)
	local pending = self.__dirtyTimers[child]
	if pending ~= nil then
		task.cancel(pending)
		self.__dirtyTimers[child] = nil
	end

	for _, descendant in child:GetDescendants() do
		self:__untrackDescendant(descendant)
	end

	local conns = self.__childConnections[child]
	if conns ~= nil then
		for _, connection in ipairs(conns) do
			connection:Disconnect()
		end
		self.__childConnections[child] = nil
	end
end

function EviSyncback:__scheduleSync(child)
	if not self:__canSync() then
		return
	end
	if not shouldTrackInstance(child) then
		return
	end

	local existing = self.__dirtyTimers[child]
	if existing ~= nil then
		task.cancel(existing)
	end

	self.__dirtyTimers[child] = task.delay(DEBOUNCE_SECONDS, function()
		self.__dirtyTimers[child] = nil
		if not self:__canSync() then
			return
		end
		if child.Parent ~= workspace then
			return
		end
		self:__flushChild(child)
	end)
end

function EviSyncback:__flushChild(child)
	local ok, modelBuffer = pcall(function()
		return SerializationService:SerializeInstancesAsync({ child })
	end)

	if not ok or modelBuffer == nil then
		Log.warn("Could not serialize workspace child {}: {}", child:GetFullName(), tostring(modelBuffer))
		return
	end

	self.__apiContext:eviSyncbackModel(child.Name, child.ClassName, modelBuffer):catch(function(err)
		Log.warn("Failed to sync workspace child {} to evi: {}", child.Name, err)
	end)
end

return EviSyncback
