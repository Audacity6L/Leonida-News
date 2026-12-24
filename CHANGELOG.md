# Changelog

## 0.12.0

**Updating:** delete `mods\a6config\news\news.txt` (keep a copy if you changed it), or the new articles will not appear.

New:

- **Unsolved killings:** if somebody dies and the police do not come after you, the article says that nobody knows who did it. Its photo shows the crime scene, taken from an angle without you in it
- **Attacks:** ten or more dead at once are breaking news, with articles of their own for cars and for an unknown attacker
- **Shots fired from a car:** the article names the car, the street and the time of the first shot
- **Stolen cars:** the unnamed owner gives a made-up interview and says when it was taken and whether it was reported. A car that is not stolen is registered to Jason or Lucia
- **Killed police officers** have articles of their own
- **Places:** articles name the street and the city or county, with 409 streets built in
- 232 vehicles with make, model and often the year

Fixed:

- A crash when the mod looked for people nearby
- Short freezes from a slow memory check
- Dark photos are brightened
- Articles that made little sense, and jokes in articles about victims. Fewer absurd articles: 15 instead of 40 percent

The new kinds of articles pass the automatic tests, but not every one has been seen in the game yet.

## 0.11.0

First regular release. The mod itself is unchanged since 0.10.0.

- Articles and photos of the scene confirmed in the game (security camera and witness photos; not every scenario has been seen yet)
- Release packages are now built and tested automatically
- README with screenshots and links

## 0.10.0 (pre-release)

First public version.

- One article per chase, after an escape, an arrest or death
- 21 scenarios, 128 articles, random words and odd details
- Photos from bodycams, dashcams, helicopters, security cameras and witnesses, with click and flash
- Everything can be changed in `news.txt`
